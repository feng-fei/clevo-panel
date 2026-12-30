#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]
//! Clevo Control Center — standalone EC / fan / keyboard-backlight / display control panel.

mod audio;
mod autostart;
mod bluetooth;
mod disk;
mod ec;
mod extra;
mod fingerprint;
mod gpu_power;
mod hotkeys;
mod net;
mod overclock;
mod sbconnect;
mod sysctl;
mod touchpad;
mod tray;
mod types;
mod xtu;

use eframe::egui;
use std::collections::VecDeque;
use std::fmt::Write as _;
use std::sync::mpsc::{self, RecvTimeoutError, Sender};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use types::{
    DiskInfo, EcFanMode, EcPowerMode, EcSnapshot, FanCurve, FanPoint, FanTable, MemoryModule,
};

const BG: egui::Color32 = egui::Color32::from_rgb(5, 9, 16);
const SIDEBAR: egui::Color32 = egui::Color32::from_rgb(7, 12, 22);
const CARD: egui::Color32 = egui::Color32::from_rgb(12, 20, 34);
const CARD_SOFT: egui::Color32 = egui::Color32::from_rgb(16, 27, 45);
const STROKE: egui::Color32 = egui::Color32::from_rgb(28, 46, 72);
const TEXT: egui::Color32 = egui::Color32::from_rgb(235, 243, 255);
const MUTED: egui::Color32 = egui::Color32::from_rgb(128, 150, 181);
const ACCENT: egui::Color32 = egui::Color32::from_rgb(56, 189, 248);
const ACCENT_DIM: egui::Color32 = egui::Color32::from_rgb(24, 91, 130);
const GOOD: egui::Color32 = egui::Color32::from_rgb(52, 211, 153);
const WARN: egui::Color32 = egui::Color32::from_rgb(251, 191, 36);
const DANGER: egui::Color32 = egui::Color32::from_rgb(248, 113, 113);
const PURPLE: egui::Color32 = egui::Color32::from_rgb(167, 139, 250);
const PANEL_DEEP: egui::Color32 = egui::Color32::from_rgb(4, 8, 14);
const INK: egui::Color32 = egui::Color32::from_rgb(3, 10, 18);

const HISTORY_CAP: usize = 120;
const HISTORY_INTERVAL_MS: u64 = 500;

#[derive(Clone, Copy, PartialEq, Eq)]
enum Page {
    Overview,
    Power,
    Tuning,
    Gpu,
    Cooling,
    Keyboard,
    Display,
    Audio,
    Network,
    Hardware,
    Diagnostics,
}

const PAGES: [Page; 11] = [
    Page::Overview,
    Page::Power,
    Page::Tuning,
    Page::Gpu,
    Page::Cooling,
    Page::Keyboard,
    Page::Display,
    Page::Audio,
    Page::Network,
    Page::Hardware,
    Page::Diagnostics,
];

impl Page {
    fn title(self) -> &'static str {
        match self {
            Self::Overview => "总览",
            Self::Power => "电源管理",
            Self::Tuning => "性能调优",
            Self::Gpu => "显卡调校",
            Self::Cooling => "散热风扇",
            Self::Keyboard => "键盘背光",
            Self::Display => "屏幕与外设",
            Self::Audio => "音频",
            Self::Network => "网络",
            Self::Hardware => "硬件与 I2C",
            Self::Diagnostics => "诊断",
        }
    }

    fn subtitle(self) -> &'static str {
        match self {
            Self::Overview => "实时遥测 · 温度与风扇 · 电池与硬件摘要",
            Self::Power => "电源模式 · 电池健康 · 实时功耗",
            Self::Tuning => "CPU 调校 · Windows 电源模式 · 电源计划",
            Self::Gpu => "GPU 超频 · 功耗覆盖 (vBIOS) · 温度与功耗",
            Self::Cooling => "风扇模式 · 偏移 · 自定义温控曲线",
            Self::Keyboard => "三分区 RGB · 亮度档位 · 灯效 · 休眠",
            Self::Display => "屏幕亮度 · 设备开关 · 显示面板信息",
            Self::Audio => "音量与静音 · 默认播放设备 · Sound Blaster Connect",
            Self::Network => "网卡状态 · 速率 · MAC/IP/DNS · 无线 SSID · 启用/禁用",
            Self::Hardware => "平台 · 内存 · 显卡 · SMBus 拓扑 · EC 寄存器",
            Self::Diagnostics => "运行状态 · 诊断报告导出 · 注意事项",
        }
    }
}

enum Command {
    Power(EcPowerMode),
    Fan(EcFanMode),
    FanOffset(u8),
    FanCurve { cpu: FanCurve, gpu: FanCurve },
    KbApply {
        level: u8,
        mode: u8,
        left: [u8; 3],
        mid: [u8; 3],
        right: [u8; 3],
    },
    KbSleep(u32),
    Brightness(u8),
    Touchpad(bool),
    Camera(bool),
    LeftWin(bool),
    LcdOff,
    PowerScheme(String),
    Overlay(extra::PowerOverlay),
    DisplayMode {
        width: u32,
        height: u32,
        refresh_hz: u32,
    },
    GpuOffsets {
        core: i32,
        mem: i32,
    },
    GpuResetOffsets,
    GpuPowerOverride(u32),
    GpuPowerOverrideRemove,
    ResetGpuDevice,
    SetWifi(bool),
    SetBluetooth(bool),
    Sleep,
    Lock,
    AdaptiveBrightness(bool),
    BrightnessAcDc { ac: u8, dc: u8 },
    ChargeLimit { enabled: bool, start: u8, stop: u8 },
    TouchpadSetting { key: String, value: i32 },
    RefreshFingerprint,
    StartBiometricService,
    CpuPowerLimits { pl1: u32, pl2: u32 },
    CpuPowerLimitsReset,
    CpuVoltage(i32),
    CpuVoltageReset,
    CpuTurboRatios { ratios: [u8; 6] },
    CpuTurboRatiosReset,
    AudioVolume(u8),
    AudioMute(bool),
    NetAdapterEnabled { name: String, enabled: bool },
    RefreshNet,
    SbSetEnabled(bool),
    SbSetProfile(String),
    SbLaunch,
    SetAutostart(bool),
    SetDiskIdle(u32),
}

impl Command {
    fn apply(self) -> Result<(), String> {
        match self {
            Self::Power(m) => ec::set_power_mode(m),
            Self::Fan(m) => ec::set_fan_mode(m),
            Self::FanOffset(p) => ec::set_fan_offset(p),
            Self::FanCurve { cpu, gpu } => ec::set_fan_curve(cpu, gpu),
            Self::KbApply {
                level,
                mode,
                left,
                mid,
                right,
            } => ec::set_kb_state(level, mode, left, mid, right),
            Self::KbSleep(secs) => ec::set_kb_sleep(secs),
            Self::Brightness(v) => ec::set_brightness(v),
            Self::Touchpad(on) => ec::set_touchpad(on),
            Self::Camera(on) => ec::set_camera(on),
            Self::LeftWin(disabled) => ec::set_left_win(disabled),
            Self::LcdOff => ec::set_lcd_off(),
            Self::PowerScheme(id) => extra::set_power_scheme(&id),
            Self::Overlay(mode) => extra::set_power_overlay(mode),
            Self::DisplayMode {
                width,
                height,
                refresh_hz,
            } => extra::set_display_mode(width, height, refresh_hz),
            Self::GpuOffsets { core, mem } => overclock::apply_gpu_clock_offsets(core, mem),
            Self::GpuResetOffsets => overclock::reset_gpu_clock_offsets(),
            Self::GpuPowerOverride(watts) => gpu_power::apply(watts),
            Self::GpuPowerOverrideRemove => gpu_power::remove(),
            Self::ResetGpuDevice => gpu_power::reset_gpu_device(),
            Self::SetWifi(on) => sysctl::set_wifi(on),
            Self::SetBluetooth(on) => sysctl::set_bluetooth(on),
            Self::Sleep => sysctl::sleep_now(),
            Self::Lock => sysctl::lock_workstation(),
            Self::AdaptiveBrightness(on) => sysctl::set_adaptive_brightness(on),
            Self::BrightnessAcDc { ac, dc } => sysctl::set_brightness_ac_dc(ac, dc),
            Self::ChargeLimit {
                enabled,
                start,
                stop,
            } => ec::set_charge_limit(enabled, start, stop),
            Self::TouchpadSetting { key, value } => touchpad::set_setting(&key, value),
            Self::RefreshFingerprint => Ok(()),
            Self::StartBiometricService => fingerprint::start_service(),
            Self::CpuPowerLimits { pl1, pl2 } => xtu::set_power_limits(pl1, pl2),
            Self::CpuPowerLimitsReset => xtu::reset_power_limits(),
            Self::CpuVoltage(mv) => xtu::set_voltage_offset_mv(mv),
            Self::CpuVoltageReset => xtu::reset_voltage_offset(),
            Self::CpuTurboRatios { ratios } => xtu::set_turbo_ratios(&ratios),
            Self::CpuTurboRatiosReset => xtu::reset_turbo_ratios(),
            Self::AudioVolume(pct) => audio::set_volume(pct),
            Self::AudioMute(on) => audio::set_muted(on),
            Self::NetAdapterEnabled { name, enabled } => {
                net::set_adapter_enabled(&name, enabled)
            }
            Self::RefreshNet => Ok(()),
            Self::SbSetEnabled(on) => sbconnect::set_enabled(on),
            Self::SbSetProfile(profile) => sbconnect::set_profile(&profile),
            Self::SbLaunch => sbconnect::launch_app(),
            Self::SetAutostart(on) => autostart::set_enabled(on),
            Self::SetDiskIdle(secs) => disk::set_idle_timeout_seconds(secs),
        }
    }
}

#[derive(Default, Clone)]
struct Shared {
    snapshot: EcSnapshot,
    autostart: bool,
    pending: bool,
    message: Option<String>,
    error: bool,
    overclock: overclock::OverclockInfo,
    gpu_offsets: Option<(i32, i32)>,
    gpu_limits: Option<((i32, i32), (i32, i32))>,
    gpu_power: gpu_power::GpuPowerInfo,
    power_schemes: Vec<extra::PowerScheme>,
    overlay: extra::OverlayState,
    display_modes: Vec<extra::DisplayMode>,
    clevo_extras: extra::ClevoExtrasInfo,
    radios: Vec<sysctl::RadioSwitch>,
    adaptive_brightness: Option<bool>,
    brightness_ac_dc: Option<(u8, u8)>,
    xtu: xtu::XtuInfo,
    audio: audio::AudioInfo,
    net: Vec<net::NetAdapter>,
    bluetooth: Vec<bluetooth::BluetoothDevice>,
    touchpad: touchpad::TouchpadInfo,
    fingerprint: fingerprint::FingerprintInfo,
    sb: sbconnect::SbConnectInfo,
    disks: Vec<DiskInfo>,
    disk_idle_ac: Option<u32>,
    disk_idle_dc: Option<u32>,
}

fn lock_shared(m: &Mutex<Shared>) -> std::sync::MutexGuard<'_, Shared> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

const BLUE: [u8; 3] = [0, 0, 255];

struct History {
    cpu_temp: VecDeque<f32>,
    gpu_temp: VecDeque<f32>,
    cpu_fan: VecDeque<f32>,
    gpu_fan: VecDeque<f32>,
    last: Instant,
}

impl History {
    fn new() -> Self {
        Self {
            cpu_temp: VecDeque::new(),
            gpu_temp: VecDeque::new(),
            cpu_fan: VecDeque::new(),
            gpu_fan: VecDeque::new(),
            last: Instant::now() - Duration::from_millis(HISTORY_INTERVAL_MS),
        }
    }
}

struct App {
    shared: Arc<Mutex<Shared>>,
    tx: Sender<Command>,
    page: Page,
    elevated: bool,
    fan_offset: f32,
    brightness: f32,
    brightness_dirty: bool,
    audio_volume: f32,
    audio_dirty: bool,
    gpu_core: f32,
    gpu_mem: f32,
    gpu_dirty: bool,
    gpu_power_watts: u32,
    gpu_power_dirty: bool,
    selected_mode: Option<(u32, u32, u32)>,
    kb_left: [u8; 3],
    kb_mid: [u8; 3],
    kb_right: [u8; 3],
    kb_dirty: bool,
    fan_loaded: bool,
    fan_cpu: [FanPoint; 4],
    fan_gpu: [FanPoint; 4],
    fan_defaults: Option<([FanPoint; 4], [FanPoint; 4])>,
    ac_brightness: f32,
    dc_brightness: f32,
    acdc_dirty: bool,
    charge_start: u8,
    charge_stop: u8,
    charge_dirty: bool,
    cpu_pl1: f32,
    cpu_pl2: f32,
    cpu_voltage: f32,
    cpu_ratios: [u8; 6],
    cpu_dirty: bool,
    history: History,
    copied_at: Option<Instant>,
}

impl App {
    fn new(cc: &eframe::CreationContext<'_>) -> Self {
        setup_theme(&cc.egui_ctx);
        ec::restore_last();
        tray::start();
        hotkeys::start();
        let shared = Arc::new(Mutex::new(Shared::default()));
        let (tx, rx) = mpsc::channel::<Command>();
        let worker_shared = shared.clone();
        std::thread::Builder::new()
            .name("clevo-ec-worker".into())
            .spawn(move || {
                let initial = ec::snapshot();
                let autostart_enabled = autostart::is_enabled();
                let overclock_info = overclock::probe();
                let gpu_offsets = overclock::get_gpu_clock_offsets();
                let gpu_limits = overclock::gpu_clock_offset_limits();
                let gpu_power = gpu_power::probe();
                let power_schemes = extra::power_schemes();
                let overlay = extra::overlay_state();
                let display_modes = extra::display_modes();
                let clevo_extras = extra::clevo_extras_info();
                let xtu_info = xtu::probe();
                {
                    let mut s = lock_shared(&worker_shared);
                    s.snapshot = initial;
                    s.autostart = autostart_enabled;
                    s.overclock = overclock_info;
                    s.gpu_offsets = gpu_offsets;
                    s.gpu_limits = gpu_limits;
                    s.gpu_power = gpu_power;
                    s.power_schemes = power_schemes;
                    s.overlay = overlay;
                    s.display_modes = display_modes;
                    s.clevo_extras = clevo_extras;
                    s.xtu = xtu_info;
                }
                let disks = disk::probe();
                let (disk_idle_ac, disk_idle_dc) = disk::idle_timeout();
                {
                    let mut s = lock_shared(&worker_shared);
                    s.disks = disks;
                    s.disk_idle_ac = disk_idle_ac;
                    s.disk_idle_dc = disk_idle_dc;
                }
                let radios = sysctl::radio_switches();
                let adaptive_brightness = sysctl::adaptive_brightness();
                let brightness_ac_dc = sysctl::brightness_ac_dc();
                {
                    let mut s = lock_shared(&worker_shared);
                    s.radios = radios;
                    s.adaptive_brightness = adaptive_brightness;
                    s.brightness_ac_dc = brightness_ac_dc;
                }
                let audio_info = audio::probe();
                let net_adapters = net::adapters();
                let bluetooth_devices = bluetooth::devices();
                let sb_info = sbconnect::probe();
                let touchpad_info = touchpad::probe();
                let fingerprint_info = fingerprint::probe();
                {
                    let mut s = lock_shared(&worker_shared);
                    s.audio = audio_info;
                    s.net = net_adapters;
                    s.bluetooth = bluetooth_devices;
                    s.touchpad = touchpad_info;
                    s.fingerprint = fingerprint_info;
                    s.sb = sb_info;
                }
                loop {
                    let (
                        applied,
                        ran_command,
                        refresh_sysctl,
                        refresh_audio,
                        refresh_net,
                        refresh_sb,
                        refresh_touchpad,
                        refresh_fingerprint,
                        refresh_autostart,
                    ) = match rx.recv_timeout(Duration::from_secs(2)) {
                        Ok(command) => {
                            {
                                let mut s = lock_shared(&worker_shared);
                                s.pending = true;
                                s.message = None;
                            }
                            let refresh_sysctl = matches!(
                                &command,
                                Command::SetWifi(_)
                                    | Command::SetBluetooth(_)
                                    | Command::AdaptiveBrightness(_)
                                    | Command::BrightnessAcDc { .. }
                            );
                            let refresh_audio = matches!(
                                &command,
                                Command::AudioVolume(_) | Command::AudioMute(_)
                            );
                            let refresh_net = matches!(
                                &command,
                                Command::NetAdapterEnabled { .. }
                                    | Command::RefreshNet
                                    | Command::SetBluetooth(_)
                            );
                            let refresh_sb = matches!(
                                &command,
                                Command::SbSetEnabled(_)
                                    | Command::SbSetProfile(_)
                                    | Command::SbLaunch
                            );
                            let refresh_touchpad = matches!(&command, Command::TouchpadSetting { .. } | Command::Touchpad(_));
                            let refresh_fingerprint = matches!(
                                &command,
                                Command::RefreshFingerprint | Command::StartBiometricService
                            );
                            let refresh_autostart = matches!(&command, Command::SetAutostart(_));
                            let result = command.apply();
                            std::thread::sleep(Duration::from_millis(180));
                            (
                                Some(result),
                                true,
                                refresh_sysctl,
                                refresh_audio,
                                refresh_net,
                                refresh_sb,
                                refresh_touchpad,
                                refresh_fingerprint,
                                refresh_autostart,
                            )
                        }
                        Err(RecvTimeoutError::Timeout) => {
                            (None, false, false, false, false, false, false, false, false)
                        }
                        Err(RecvTimeoutError::Disconnected) => break,
                    };
                    let snapshot = ec::snapshot();
                    let disks = disk::probe();
                    let (disk_idle_ac, disk_idle_dc) = disk::idle_timeout();
                    let gpu_offsets = overclock::get_gpu_clock_offsets();
                    let gpu_power = gpu_power::probe();
                    let refreshed = if ran_command {
                        Some((
                            extra::power_schemes(),
                            extra::overlay_state(),
                            overclock::gpu_clock_offset_limits(),
                        ))
                    } else {
                        None
                    };
                    let refreshed_sysctl = if refresh_sysctl {
                        Some((
                            sysctl::radio_switches(),
                            sysctl::adaptive_brightness(),
                            sysctl::brightness_ac_dc(),
                        ))
                    } else {
                        None
                    };
                    let refreshed_audio = if refresh_audio {
                        Some(audio::probe())
                    } else {
                        None
                    };
                    let refreshed_net = if refresh_net {
                        Some((net::adapters(), bluetooth::devices()))
                    } else {
                        None
                    };
                    let refreshed_sb = if refresh_sb {
                        Some(sbconnect::probe())
                    } else {
                        None
                    };
                    let refreshed_touchpad = if refresh_touchpad {
                        Some(touchpad::probe())
                    } else {
                        None
                    };
                    let refreshed_fingerprint = if refresh_fingerprint {
                        Some(fingerprint::probe())
                    } else {
                        None
                    };
                    let refreshed_autostart = if refresh_autostart {
                        Some(autostart::is_enabled())
                    } else {
                        None
                    };
                    let xtu_info = xtu::refresh();
                    {
                        let mut s = lock_shared(&worker_shared);
                        s.snapshot = snapshot;
                        s.disks = disks;
                        s.disk_idle_ac = disk_idle_ac;
                        s.disk_idle_dc = disk_idle_dc;
                        s.gpu_offsets = gpu_offsets;
                        s.gpu_power = gpu_power;
                        s.xtu = xtu_info;
                        if let Some((schemes, overlay, limits)) = refreshed {
                            s.power_schemes = schemes;
                            s.overlay = overlay;
                            s.gpu_limits = limits;
                        }
                        if let Some((radios, adaptive, acdc)) = refreshed_sysctl {
                            s.radios = radios;
                            s.adaptive_brightness = adaptive;
                            s.brightness_ac_dc = acdc;
                        }
                        if let Some(a) = refreshed_audio {
                            s.audio = a;
                        }
                        if let Some((n, bt)) = refreshed_net {
                            s.net = n;
                            s.bluetooth = bt;
                        }
                        if let Some(sb) = refreshed_sb {
                            s.sb = sb;
                        }
                        if let Some(tp) = refreshed_touchpad {
                            s.touchpad = tp;
                        }
                        if let Some(f) = refreshed_fingerprint {
                            s.fingerprint = f;
                        }
                        if let Some(enabled) = refreshed_autostart {
                            s.autostart = enabled;
                        }
                        if let Some(result) = applied {
                            s.pending = false;
                            s.error = result.is_err();
                            s.message = Some(match result {
                                Ok(()) => "已应用".into(),
                                Err(e) => format!("失败：{e}"),
                            });
                        }
                    }
                }
            })
            .expect("spawn EC worker");
        Self {
            shared,
            tx,
            page: Page::Overview,
            elevated: is_elevated(),
            fan_offset: 0.0,
            brightness: 0.0,
            brightness_dirty: false,
            audio_volume: 0.0,
            audio_dirty: false,
            gpu_core: 0.0,
            gpu_mem: 0.0,
            gpu_dirty: false,
            gpu_power_watts: 100,
            gpu_power_dirty: false,
            selected_mode: None,
            kb_left: BLUE,
            kb_mid: BLUE,
            kb_right: BLUE,
            kb_dirty: false,
            fan_loaded: false,
            fan_cpu: [FanPoint::default(); 4],
            fan_gpu: [FanPoint::default(); 4],
            fan_defaults: None,
            ac_brightness: 0.0,
            dc_brightness: 0.0,
            acdc_dirty: false,
            charge_start: 70,
            charge_stop: 80,
            charge_dirty: false,
            cpu_pl1: 45.0,
            cpu_pl2: 68.0,
            cpu_voltage: 0.0,
            cpu_ratios: [39; 6],
            cpu_dirty: false,
            history: History::new(),
            copied_at: None,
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
    visuals.window_fill = CARD;
    visuals.window_stroke = egui::Stroke::new(1.0_f32, STROKE);
    visuals.extreme_bg_color = PANEL_DEEP;
    visuals.faint_bg_color = egui::Color32::from_rgb(12, 22, 38);
    visuals.override_text_color = Some(TEXT);
    visuals.widgets.noninteractive.bg_stroke = egui::Stroke::new(1.0_f32, STROKE);
    visuals.widgets.noninteractive.fg_stroke = egui::Stroke::new(1.0_f32, TEXT);
    visuals.widgets.inactive.fg_stroke = egui::Stroke::new(1.0_f32, TEXT);
    visuals.widgets.hovered.fg_stroke = egui::Stroke::new(1.0_f32, egui::Color32::WHITE);
    visuals.widgets.active.fg_stroke = egui::Stroke::new(1.0_f32, egui::Color32::WHITE);
    visuals.widgets.open.fg_stroke = egui::Stroke::new(1.0_f32, egui::Color32::WHITE);
    visuals.widgets.inactive.bg_fill = egui::Color32::from_rgb(15, 27, 45);
    visuals.widgets.inactive.weak_bg_fill = egui::Color32::from_rgb(15, 27, 45);
    visuals.widgets.inactive.bg_stroke = egui::Stroke::new(1.0_f32, STROKE);
    visuals.widgets.hovered.bg_fill = egui::Color32::from_rgb(20, 40, 66);
    visuals.widgets.hovered.weak_bg_fill = egui::Color32::from_rgb(20, 40, 66);
    visuals.widgets.hovered.bg_stroke = egui::Stroke::new(1.0_f32, ACCENT);
    visuals.widgets.active.bg_fill = egui::Color32::from_rgb(24, 56, 90);
    visuals.widgets.active.weak_bg_fill = egui::Color32::from_rgb(24, 56, 90);
    visuals.widgets.active.bg_stroke = egui::Stroke::new(1.0_f32, ACCENT);
    visuals.selection.bg_fill = ACCENT_DIM;
    visuals.selection.stroke = egui::Stroke::new(1.0_f32, egui::Color32::WHITE);
    ctx.set_visuals(visuals);
    let mut style = (*ctx.style()).clone();
    style.spacing.item_spacing = egui::vec2(10.0, 10.0);
    style.spacing.button_padding = egui::vec2(16.0, 8.0);
    style.spacing.interact_size.y = 34.0;
    ctx.set_style(style);
}

// ---------------------------------------------------------------------------
// Formatting / data helpers
// ---------------------------------------------------------------------------

fn fmt_f(v: Option<f32>, digits: usize, unit: &str) -> String {
    match v {
        Some(v) => format!("{v:.digits$}{unit}"),
        None => "—".into(),
    }
}

fn fmt_u(v: Option<u32>, unit: &str) -> String {
    match v {
        Some(v) => format!("{v}{unit}"),
        None => "—".into(),
    }
}

fn fmt_temp(v: Option<u8>) -> String {
    match v {
        Some(t) => format!("{t} °C"),
        None => "—".into(),
    }
}

fn fmt_bool(v: Option<bool>, yes: &str, no: &str) -> String {
    match v {
        Some(true) => yes.to_string(),
        Some(false) => no.to_string(),
        None => "—".to_string(),
    }
}

fn opt_text(v: Option<&str>) -> &str {
    match v {
        Some(t) if !t.trim().is_empty() => t.trim(),
        _ => "—",
    }
}

fn opt_map(v: Option<&'static str>) -> String {
    match v {
        Some(t) => t.to_string(),
        None => "—".to_string(),
    }
}

fn fmt_bytes(v: u64) -> String {
    const KIB: f64 = 1024.0;
    const MIB: f64 = 1024.0 * 1024.0;
    const GIB: f64 = 1024.0 * 1024.0 * 1024.0;
    let f = v as f64;
    if f >= GIB {
        format!("{:.2} GB", f / GIB)
    } else if f >= MIB {
        format!("{:.1} MB", f / MIB)
    } else if f >= KIB {
        format!("{:.1} KB", f / KIB)
    } else {
        format!("{v} B")
    }
}

fn fmt_traffic(rx: Option<u64>, tx: Option<u64>) -> String {
    match (rx, tx) {
        (Some(r), Some(t)) => format!("↓ {} · ↑ {}", fmt_bytes(r), fmt_bytes(t)),
        (Some(r), None) => format!("↓ {}", fmt_bytes(r)),
        (None, Some(t)) => format!("↑ {}", fmt_bytes(t)),
        (None, None) => "—".into(),
    }
}

fn temp_color(t: Option<u8>) -> egui::Color32 {
    match t {
        Some(t) if t >= 85 => DANGER,
        Some(t) if t >= 70 => WARN,
        Some(_) => TEXT,
        None => MUTED,
    }
}

fn gpu_temp_color(t: Option<u32>) -> egui::Color32 {
    match t {
        Some(t) if t >= 85 => DANGER,
        Some(t) if t >= 70 => WARN,
        Some(_) => TEXT,
        None => MUTED,
    }
}

fn ram_speed_voltage_text(mem: &[MemoryModule]) -> String {
    let mut mts: Vec<u32> = mem
        .iter()
        .map(|m| {
            if m.configured_mts > 0 {
                m.configured_mts
            } else {
                m.speed_mts
            }
        })
        .filter(|&v| v > 0)
        .collect();
    mts.sort_unstable();
    mts.dedup();
    let mut mv: Vec<u32> = mem
        .iter()
        .map(|m| m.configured_voltage_mv)
        .filter(|&v| v > 0)
        .collect();
    mv.sort_unstable();
    mv.dedup();
    let sp = if mts.is_empty() {
        "—".to_string()
    } else {
        format!(
            "{} MT/s",
            mts.iter()
                .map(|v| v.to_string())
                .collect::<Vec<_>>()
                .join("/")
        )
    };
    let volt = if mv.is_empty() {
        "—".to_string()
    } else {
        format!(
            "{} V",
            mv.iter()
                .map(|v| format!("{:.2}", *v as f32 / 1000.0))
                .collect::<Vec<_>>()
                .join("/")
        )
    };
    format!("{sp} · {volt}")
}

fn disk_temp_color(t: Option<u16>) -> egui::Color32 {
    match t {
        Some(t) if t >= 55 => DANGER,
        Some(t) if t >= 45 => WARN,
        Some(_) => GOOD,
        None => MUTED,
    }
}

fn disk_health_color(health: &str) -> egui::Color32 {
    if health.contains("健康") || health.eq_ignore_ascii_case("healthy") {
        GOOD
    } else if health.contains("警告") || health.eq_ignore_ascii_case("warning") {
        WARN
    } else if health.contains("异常") || health.eq_ignore_ascii_case("unhealthy") {
        DANGER
    } else {
        MUTED
    }
}

fn fan_color(rpm: Option<u32>) -> egui::Color32 {
    match rpm {
        Some(r) if r > 0 => ACCENT,
        Some(_) => TEXT,
        None => MUTED,
    }
}

fn power_mode_name(m: EcPowerMode) -> &'static str {
    match m {
        EcPowerMode::Quiet => "安静",
        EcPowerMode::PowerSaving => "省电",
        EcPowerMode::Entertainment => "娱乐",
        EcPowerMode::Performance => "性能",
    }
}

fn fan_mode_name(m: EcFanMode) -> &'static str {
    match m {
        EcFanMode::Auto => "自动",
        EcFanMode::Max => "最大",
        EcFanMode::Silent => "静音",
        EcFanMode::MaxQ => "MAX-Q",
        EcFanMode::Custom => "自定义曲线",
    }
}

fn kb_mode_name(m: u8) -> &'static str {
    match m {
        1 => "静态分区",
        0 => "随机",
        2 => "呼吸",
        3 => "循环",
        4 => "波浪",
        5 => "律动",
        6 => "节奏",
        7 => "闪烁",
        _ => "未知",
    }
}

fn kb_level_name(l: u8) -> &'static str {
    match l {
        0 => "关闭",
        1 => "25%",
        2 => "50%",
        3 => "75%",
        4 => "100%",
        _ => "未知",
    }
}

fn battery_health(s: &EcSnapshot) -> Option<f32> {
    match (s.battery_full_mwh, s.battery_design_mwh) {
        (Some(full), Some(design)) if design > 0 => Some(full as f32 * 100.0 / design as f32),
        _ => None,
    }
}

fn state_path() -> String {
    match std::env::var("LOCALAPPDATA") {
        Ok(v) if !v.trim().is_empty() => format!("{v}\\ClevoPanel\\state.txt"),
        _ => "%LOCALAPPDATA%\\ClevoPanel\\state.txt".to_string(),
    }
}

fn clean_field(s: &str) -> String {
    let cleaned: String = s.chars().filter(|c| !c.is_control()).collect();
    let t = cleaned.trim();
    if t.is_empty() {
        "—".to_string()
    } else {
        t.to_string()
    }
}

fn status_ok(st: &str) -> bool {
    let t = st.trim().to_ascii_lowercase();
    t == "ok"
        || t.contains("started")
        || t.contains("running")
        || t.contains("正常")
        || t.contains("启动")
}

fn hex_str(c: [u8; 3]) -> String {
    format!("#{:02X}{:02X}{:02X}", c[0], c[1], c[2])
}

fn rgb(c: [u8; 3]) -> egui::Color32 {
    egui::Color32::from_rgb(c[0], c[1], c[2])
}

fn luma(c: [u8; 3]) -> f32 {
    0.299 * c[0] as f32 + 0.587 * c[1] as f32 + 0.114 * c[2] as f32
}

fn text_on(c: [u8; 3]) -> egui::Color32 {
    if luma(c) > 140.0 {
        INK
    } else {
        egui::Color32::WHITE
    }
}

fn push_hist(q: &mut VecDeque<f32>, v: Option<f32>) {
    if let Some(v) = v {
        while q.len() >= HISTORY_CAP {
            q.pop_front();
        }
        q.push_back(v);
    }
}

fn ec_reg_note(addr: u8) -> &'static str {
    match addr {
        0x07 => "CPU 温度",
        0x32 => "电池电压低字节",
        0x33 => "电池电压高字节",
        0x38 => "电池电量",
        0x52..=0x59 => "电池型号",
        0x5E..=0x65 => "电池化学",
        0xCE => "CPU 风扇占空比原始值",
        0xCF => "GPU 风扇占空比原始值",
        0xD0 => "CPU 转速高字节",
        0xD1 => "CPU 转速低字节",
        0xD2 => "GPU 转速高字节",
        0xD3 => "GPU 转速低字节",
        0xE0 => "风扇模式",
        0xE1 => "状态",
        _ => "EC RAM",
    }
}

fn fmt_curve(c: &FanCurve) -> String {
    c.points
        .iter()
        .enumerate()
        .map(|(i, p)| format!("P{} {}°C/{}%", i + 1, p.temp, p.duty))
        .collect::<Vec<String>>()
        .join(" · ")
}

const OVERLAY_OPTIONS: [(extra::PowerOverlay, &str, &str); 3] = [
    (
        extra::PowerOverlay::BestPowerEfficiency,
        "最佳能效",
        "降低性能换取最长续航",
    ),
    (
        extra::PowerOverlay::Balanced,
        "均衡",
        "性能与能效自动平衡",
    ),
    (
        extra::PowerOverlay::BestPerformance,
        "最佳性能",
        "优先释放 CPU / GPU 性能",
    ),
];

const STANDARD_SCHEMES: [(&str, &str); 3] = [
    ("a1841308-3541-4fab-bc81-f71556f20b4a", "节能"),
    ("381b4222-f694-41f0-9685-ff5bb260df2e", "平衡"),
    ("8c5e7fda-e8bf-4a96-9a85-a6e23a8c635c", "高性能"),
];

fn overlay_mode_name(m: extra::PowerOverlay) -> &'static str {
    match m {
        extra::PowerOverlay::BestPowerEfficiency => "最佳能效",
        extra::PowerOverlay::Balanced => "均衡",
        extra::PowerOverlay::BestPerformance => "最佳性能",
    }
}

fn active_scheme_id(schemes: &[extra::PowerScheme]) -> Option<String> {
    schemes
        .iter()
        .find(|p| p.active)
        .map(|p| p.id.to_ascii_lowercase())
}

fn fmt_offsets(o: Option<(i32, i32)>) -> String {
    match o {
        Some((core, mem)) => format!("核心 {core:+} MHz · 显存 {mem:+} MHz"),
        None => "—".into(),
    }
}

/// Safe slider ranges derived from NVML limits, capped to OEM-recommended offsets.
fn gpu_offset_ranges(limits: Option<((i32, i32), (i32, i32))>) -> (i32, i32, i32, i32) {
    let (mut core_min, mut core_max) = (-200, 700);
    let (mut mem_min, mut mem_max) = (-300, 300);
    if let Some(((c_lo, c_hi), (m_lo, m_hi))) = limits {
        let lo = c_lo.max(-200);
        let hi = c_hi.min(700);
        if lo < hi {
            core_min = lo;
            core_max = hi;
        }
        let lo = m_lo.max(-300);
        let hi = m_hi.min(300);
        if lo < hi {
            mem_min = lo;
            mem_max = hi;
        }
    }
    (core_min, core_max, mem_min, mem_max)
}

// ---------------------------------------------------------------------------
// Painting / layout helpers
// ---------------------------------------------------------------------------

fn card<R>(ui: &mut egui::Ui, add: impl FnOnce(&mut egui::Ui) -> R) -> R {
    let shadow = egui::epaint::Shadow {
        offset: [0, 6],
        blur: 18,
        spread: 0,
        color: egui::Color32::from_rgba_unmultiplied(0, 0, 0, 75),
    };
    let shown = egui::Frame::group(ui.style())
        .fill(CARD)
        .stroke(egui::Stroke::new(1.0_f32, STROKE))
        .corner_radius(14)
        .inner_margin(egui::Margin::same(16))
        .shadow(shadow)
        .show(ui, |ui| {
            ui.set_width(ui.available_width());
            add(ui)
        });
    let rect = shown.response.rect;
    let p = ui.painter();
    p.rect_filled(
        egui::Rect::from_min_size(
            egui::pos2(rect.left() + 18.0, rect.top() + 1.0),
            egui::vec2(54.0, 2.0),
        ),
        egui::CornerRadius::same(1),
        egui::Color32::from_rgba_unmultiplied(56, 189, 248, 120),
    );
    shown.inner
}fn sub_card<R>(ui: &mut egui::Ui, add: impl FnOnce(&mut egui::Ui) -> R) -> R {
    egui::Frame::group(ui.style())
        .fill(CARD_SOFT)
        .stroke(egui::Stroke::new(1.0_f32, egui::Color32::from_rgb(24, 40, 63)))
        .corner_radius(11)
        .inner_margin(egui::Margin::same(12))
        .show(ui, |ui| {
            ui.set_width(ui.available_width());
            add(ui)
        })
        .inner
}fn dot(ui: &mut egui::Ui, color: egui::Color32, size: f32) {
    let (rect, _) = ui.allocate_exact_size(egui::vec2(size, size), egui::Sense::hover());
    let p = ui.painter();
    p.circle_filled(
        rect.center(),
        size * 0.85,
        egui::Color32::from_rgba_unmultiplied(color.r(), color.g(), color.b(), 42),
    );
    p.circle_filled(rect.center(), size * 0.5, color);
}fn pill(ui: &mut egui::Ui, text: &str, color: egui::Color32) {
    let [r, g, b, _] = color.to_array();
    egui::Frame::NONE
        .fill(egui::Color32::from_rgba_unmultiplied(r, g, b, 28))
        .stroke(egui::Stroke::new(
            1.0_f32,
            egui::Color32::from_rgba_unmultiplied(r, g, b, 130),
        ))
        .corner_radius(7)
        .inner_margin(egui::Margin::symmetric(8, 2))
        .show(ui, |ui| {
            ui.label(
                egui::RichText::new(text)
                    .size(10.5)
                    .strong()
                    .color(color),
            );
        });
}fn card_header(ui: &mut egui::Ui, title: &str, right: Option<&str>, dot_color: egui::Color32) {
    ui.horizontal(|ui| {
        let (bar, _) = ui.allocate_exact_size(egui::vec2(4.0, 16.0), egui::Sense::hover());
        let p = ui.painter();
        p.rect_filled(
            bar.expand(2.0),
            egui::CornerRadius::same(4),
            egui::Color32::from_rgba_unmultiplied(
                dot_color.r(),
                dot_color.g(),
                dot_color.b(),
                38,
            ),
        );
        p.rect_filled(bar, egui::CornerRadius::same(2), dot_color);
        ui.add_space(1.0);
        ui.label(egui::RichText::new(title).size(15.5).strong().color(TEXT));
        if let Some(r) = right {
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                ui.label(egui::RichText::new(r).size(11.0).color(MUTED));
            });
        }
    });
}fn kv_row(ui: &mut egui::Ui, key: &str, value: &str, color: egui::Color32) {
    let width = ui.available_width().max(80.0);
    let (rect, _) = ui.allocate_exact_size(egui::vec2(width, 23.0), egui::Sense::hover());
    let p = ui.painter();
    p.text(
        egui::pos2(rect.left(), rect.center().y),
        egui::Align2::LEFT_CENTER,
        key,
        egui::FontId::proportional(12.5),
        MUTED,
    );
    p.text(
        egui::pos2(rect.right(), rect.center().y),
        egui::Align2::RIGHT_CENTER,
        value,
        egui::FontId::proportional(13.2),
        color,
    );
}fn kv_block(ui: &mut egui::Ui, key: &str, value: &str, color: egui::Color32) {
    ui.label(egui::RichText::new(key).size(11.5).color(MUTED));
    ui.label(egui::RichText::new(value).size(14.0).color(color));
}

fn progress(ui: &mut egui::Ui, frac: f32, color: egui::Color32, height: f32) {
    let width = ui.available_width().max(40.0);
    let h = height.max(6.0);
    let (rect, _) = ui.allocate_exact_size(egui::vec2(width, h), egui::Sense::hover());
    let cr = egui::CornerRadius::same((h * 0.5).round() as u8);
    let p = ui.painter();
    p.rect_filled(rect, cr, PANEL_DEEP);
    p.rect_stroke(
        rect,
        cr,
        egui::Stroke::new(1.0_f32, egui::Color32::from_rgb(20, 36, 58)),
        egui::StrokeKind::Inside,
    );
    let f = frac.clamp(0.0, 1.0);
    if f > 0.005 {
        let fw = (width * f).max(h).min(width);
        let fill_rect = egui::Rect::from_min_size(rect.min, egui::vec2(fw, h));
        p.rect_filled(fill_rect, cr, color);
        let hi = egui::Rect::from_min_size(
            egui::pos2(fill_rect.left() + 2.0, fill_rect.top() + 1.0),
            egui::vec2((fw - 4.0).max(0.0), (h * 0.34).max(1.0)),
        );
        if hi.width() > 0.0 {
            p.rect_filled(
                hi,
                egui::CornerRadius::same(1),
                egui::Color32::from_rgba_unmultiplied(255, 255, 255, 42),
            );
        }
    }
}fn chip(ui: &mut egui::Ui, text: &str, active: bool) -> egui::Response {
    let rt = if active {
        egui::RichText::new(text).size(13.0).strong().color(INK)
    } else {
        egui::RichText::new(text).size(13.0).strong().color(TEXT)
    };
    let mut btn = egui::Button::new(rt)
        .corner_radius(9)
        .min_size(egui::vec2(0.0, 31.0));
    if active {
        btn = btn
            .fill(ACCENT)
            .stroke(egui::Stroke::new(1.0_f32, egui::Color32::from_rgb(145, 225, 255)));
    } else {
        btn = btn
            .fill(CARD_SOFT)
            .stroke(egui::Stroke::new(1.0_f32, STROKE));
    }
    ui.add(btn)
}fn primary_button(ui: &mut egui::Ui, text: &str) -> egui::Response {
    ui.add(
        egui::Button::new(egui::RichText::new(text).size(13.5).strong().color(INK))
            .fill(ACCENT)
            .stroke(egui::Stroke::new(1.0_f32, egui::Color32::from_rgb(145, 225, 255)))
            .corner_radius(10)
            .min_size(egui::vec2(0.0, 34.0)),
    )
}fn ghost_button(ui: &mut egui::Ui, text: &str) -> egui::Response {
    ui.add(
        egui::Button::new(egui::RichText::new(text).size(13.0).strong().color(TEXT))
            .fill(CARD_SOFT)
            .stroke(egui::Stroke::new(1.0_f32, STROKE))
            .corner_radius(10)
            .min_size(egui::vec2(0.0, 34.0)),
    )
}fn kpi_width(ui: &egui::Ui, cols: usize) -> f32 {
    let avail = ui.available_width();
    let gap = 8.0 * (cols as f32 - 1.0);
    ((avail - gap) / cols as f32 - 31.0).max(96.0)
}

fn click_card<R>(
    ui: &mut egui::Ui,
    id: egui::Id,
    active: bool,
    add: impl FnOnce(&mut egui::Ui) -> R,
) -> (bool, R) {
    let (fill, stroke) = if active {
        (
            egui::Color32::from_rgb(14, 40, 68),
            egui::Stroke::new(1.0_f32, ACCENT),
        )
    } else {
        (CARD, egui::Stroke::new(1.0_f32, STROKE))
    };
    let inner = egui::Frame::group(ui.style())
        .fill(fill)
        .stroke(stroke)
        .corner_radius(14)
        .inner_margin(egui::Margin::same(14))
        .show(ui, |ui| {
            ui.set_width(ui.available_width());
            add(ui)
        });
    let resp = ui.interact(inner.response.rect, id, egui::Sense::click());
    if resp.hovered() && !active {
        ui.painter().rect_stroke(
            inner.response.rect,
            egui::CornerRadius::same(14),
            egui::Stroke::new(1.0_f32, ACCENT),
            egui::StrokeKind::Inside,
        );
    }
    (resp.clicked(), inner.inner)
}fn kpi_tile(
    ui: &mut egui::Ui,
    width: f32,
    label: &str,
    value: &str,
    sub: &str,
    color: egui::Color32,
) {
    let shadow = egui::epaint::Shadow {
        offset: [0, 5],
        blur: 16,
        spread: 0,
        color: egui::Color32::from_rgba_unmultiplied(0, 0, 0, 65),
    };
    let shown = egui::Frame::group(ui.style())
        .fill(CARD)
        .stroke(egui::Stroke::new(1.0_f32, STROKE))
        .corner_radius(14)
        .inner_margin(egui::Margin::same(14))
        .shadow(shadow)
        .show(ui, |ui| {
            ui.set_min_width(width);
            ui.set_max_width(width);
            ui.set_min_height(68.0);
            ui.set_max_height(68.0);
            ui.vertical(|ui| {
                ui.add(
                    egui::Label::new(egui::RichText::new(label).size(12.0).color(MUTED))
                        .truncate(),
                );
                ui.add_space(1.0);
                let value_size = if value.chars().count() > 9 { 21.0 } else { 26.0 };
                ui.add(
                    egui::Label::new(
                        egui::RichText::new(value)
                            .size(value_size)
                            .strong()
                            .color(color),
                    )
                    .truncate(),
                );
                ui.add(
                    egui::Label::new(egui::RichText::new(sub).size(11.0).color(MUTED))
                        .truncate(),
                );
            });
        });
    let rect = shown.response.rect;
    let p = ui.painter();
    let [r, g, b, _] = color.to_array();
    p.rect_filled(
        egui::Rect::from_min_size(
            egui::pos2(rect.left() + 14.0, rect.top() + 1.0),
            egui::vec2(46.0, 2.0),
        ),
        egui::CornerRadius::same(1),
        color,
    );
    p.circle_filled(
        egui::pos2(rect.right() - 15.0, rect.top() + 15.0),
        6.0,
        egui::Color32::from_rgba_unmultiplied(r, g, b, 35),
    );
    p.circle_filled(
        egui::pos2(rect.right() - 15.0, rect.top() + 15.0),
        2.5,
        color,
    );
}fn sparkline_card(
    ui: &mut egui::Ui,
    title: &str,
    unit: &str,
    data: &VecDeque<f32>,
    color: egui::Color32,
) {
    let outer_w = ui.available_width();
    let inner_w = (outer_w - 26.0).max(80.0);
    egui::Frame::group(ui.style())
        .fill(CARD_SOFT)
        .stroke(egui::Stroke::new(1.0_f32, egui::Color32::from_rgb(24, 40, 63)))
        .corner_radius(11)
        .inner_margin(egui::Margin::same(12))
        .show(ui, |ui| {
            ui.set_width(inner_w);
            ui.set_max_width(inner_w);
            let cur = data.back().copied();
            let mut mn = f32::INFINITY;
            let mut mx = f32::NEG_INFINITY;
            for v in data.iter() {
                if *v < mn {
                    mn = *v;
                }
                if *v > mx {
                    mx = *v;
                }
            }
            ui.horizontal(|ui| {
                ui.label(egui::RichText::new(title).size(12.0).color(MUTED));
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    let cur_txt = match cur {
                        Some(v) => format!("{v:.0}{unit}"),
                        None => "—".into(),
                    };
                    ui.label(egui::RichText::new(cur_txt).size(16.0).strong().color(color));
                });
            });
            let (rect, _) = ui.allocate_exact_size(egui::vec2(inner_w, 58.0), egui::Sense::hover());
            let p = ui.painter().clone();
            p.rect_filled(rect, egui::CornerRadius::same(8), PANEL_DEEP);
            p.rect_stroke(
                rect,
                egui::CornerRadius::same(8),
                egui::Stroke::new(1.0_f32, egui::Color32::from_rgb(18, 34, 56)),
                egui::StrokeKind::Inside,
            );
            let grid = egui::Color32::from_rgba_unmultiplied(80, 140, 210, 22);
            for i in 1..3 {
                let y = rect.top() + rect.height() * i as f32 / 3.0;
                p.line_segment(
                    [
                        egui::pos2(rect.left() + 1.0, y),
                        egui::pos2(rect.right() - 1.0, y),
                    ],
                    egui::Stroke::new(1.0_f32, grid),
                );
            }
            if data.len() >= 2 {
                let span = (mx - mn).max(1.0);
                let pad_x = 6.0;
                let pad_y = 7.0;
                let n = data.len();
                let pts: Vec<egui::Pos2> = data
                    .iter()
                    .enumerate()
                    .map(|(i, v)| {
                        let x = rect.left()
                            + pad_x
                            + (rect.width() - pad_x * 2.0) * i as f32 / (n - 1) as f32;
                        let y = rect.bottom()
                            - pad_y
                            - (rect.height() - pad_y * 2.0) * ((*v - mn) / span);
                        egui::pos2(x, y)
                    })
                    .collect();
                let fill = egui::Color32::from_rgba_unmultiplied(
                    color.r(),
                    color.g(),
                    color.b(),
                    44,
                );
                for seg in pts.windows(2) {
                    let y = seg[0].y.max(seg[1].y);
                    p.rect_filled(
                        egui::Rect::from_min_max(
                            egui::pos2(seg[0].x, y),
                            egui::pos2(seg[1].x + 0.5, rect.bottom() - 2.0),
                        ),
                        egui::CornerRadius::same(0),
                        fill,
                    );
                }
                for seg in pts.windows(2) {
                    p.line_segment([seg[0], seg[1]], egui::Stroke::new(2.0_f32, color));
                }
                if let Some(last) = pts.last() {
                    p.circle_filled(
                        *last,
                        6.0,
                        egui::Color32::from_rgba_unmultiplied(color.r(), color.g(), color.b(), 48),
                    );
                    p.circle_filled(*last, 3.0, color);
                }
            } else {
                p.text(
                    rect.center(),
                    egui::Align2::CENTER_CENTER,
                    "采样中…",
                    egui::FontId::proportional(11.0),
                    MUTED,
                );
            }
            ui.add_space(2.0);
            let cap = if data.is_empty() {
                "暂无采样数据 · 每 0.5 秒记录一次".to_string()
            } else {
                format!(
                    "最小 {:.0}{unit}  ·  最大 {:.0}{unit}  ·  采样 {} 点",
                    mn,
                    mx,
                    data.len()
                )
            };
            ui.label(egui::RichText::new(cap).size(11.0).color(MUTED));
        });
}fn curve_duty(points: &[FanPoint; 4], t: f32) -> f32 {
    let p: Vec<(f32, f32)> = points
        .iter()
        .map(|q| (q.temp as f32, q.duty as f32))
        .collect();
    if t <= p[0].0 {
        return p[0].1;
    }
    for w in p.windows(2) {
        if t <= w[1].0 {
            let span = (w[1].0 - w[0].0).abs().max(0.1);
            let k = ((t - w[0].0) / span).clamp(0.0, 1.0);
            return w[0].1 + (w[1].1 - w[0].1) * k;
        }
    }
    p[3].1
}

fn curve_preview(
    ui: &mut egui::Ui,
    width: f32,
    height: f32,
    points: &[FanPoint; 4],
    color: egui::Color32,
) {
    let (rect, _) = ui.allocate_exact_size(egui::vec2(width, height), egui::Sense::hover());
    let p = ui.painter().clone();
    p.rect_filled(rect, egui::CornerRadius::same(8), PANEL_DEEP);
    let area = egui::Rect::from_min_max(
        egui::pos2(rect.left() + 10.0, rect.top() + 10.0),
        egui::pos2(rect.right() - 10.0, rect.bottom() - 10.0),
    );
    let grid = egui::Color32::from_rgb(26, 37, 54);
    for i in 0..=4 {
        let y = area.top() + area.height() * i as f32 / 4.0;
        p.line_segment(
            [egui::pos2(area.left(), y), egui::pos2(area.right(), y)],
            egui::Stroke::new(1.0_f32, grid),
        );
    }
    for i in 0..=3 {
        let x = area.left() + area.width() * i as f32 / 3.0;
        p.line_segment(
            [egui::pos2(x, area.top()), egui::pos2(x, area.bottom())],
            egui::Stroke::new(1.0_f32, grid),
        );
    }
    let x_of = |t: f32| area.left() + area.width() * ((t - 30.0) / 70.0).clamp(0.0, 1.0);
    let y_of = |d: f32| area.bottom() - area.height() * (d / 100.0).clamp(0.0, 1.0);
    let fill = egui::Color32::from_rgba_unmultiplied(color.r(), color.g(), color.b(), 40);
    let steps = ((area.width() / 3.0).round() as i32).max(8);
    for i in 0..steps {
        let x0 = area.left() + area.width() * i as f32 / steps as f32;
        let x1 = area.left() + area.width() * (i + 1) as f32 / steps as f32;
        let t = 30.0 + 70.0 * (i as f32 + 0.5) / steps as f32;
        let y = y_of(curve_duty(points, t));
        p.rect_filled(
            egui::Rect::from_min_max(egui::pos2(x0, y), egui::pos2(x1 + 0.5, area.bottom())),
            egui::CornerRadius::same(0),
            fill,
        );
    }
    let segs = 64;
    let mut prev: Option<egui::Pos2> = None;
    for i in 0..=segs {
        let t = 30.0 + 70.0 * i as f32 / segs as f32;
        let cur = egui::pos2(x_of(t), y_of(curve_duty(points, t)));
        if let Some(pr) = prev {
            p.line_segment([pr, cur], egui::Stroke::new(2.5_f32, color));
        }
        prev = Some(cur);
    }
    for (i, q) in points.iter().enumerate() {
        let c = egui::pos2(x_of(q.temp as f32), y_of(q.duty as f32));
        p.circle_filled(c, 4.5, PANEL_DEEP);
        p.circle_filled(
            c,
            3.5,
            if i == 0 || i == 3 {
                color
            } else {
                egui::Color32::WHITE
            },
        );
    }
}

fn curve_column(ui: &mut egui::Ui, title: &str, color: egui::Color32, pts: &mut [FanPoint; 4]) {
    let w = ui.available_width();
    ui.horizontal(|ui| {
        dot(ui, color, 8.0);
        ui.label(egui::RichText::new(title).size(14.0).strong().color(TEXT));
        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
            ui.label(
                egui::RichText::new(format!("{}°C → {}°C", pts[0].temp, pts[3].temp))
                    .size(11.0)
                    .color(MUTED),
            );
        });
    });
    curve_preview(ui, w, 150.0, pts, color);
    ui.add_space(2.0);
    ui.label(
        egui::RichText::new(format!(
            "端点固定：P1 {}°C / {}%  ·  P4 {}°C / {}%",
            pts[0].temp, pts[0].duty, pts[3].temp, pts[3].duty
        ))
        .size(11.0)
        .color(MUTED),
    );
    ui.add_space(4.0);
    ui.add(egui::Slider::new(&mut pts[1].temp, 30..=95).text("T2 °C"));
    ui.add(egui::Slider::new(&mut pts[2].temp, 30..=100).text("T3 °C"));
    ui.add(egui::Slider::new(&mut pts[1].duty, 0..=100).text("D2 %"));
    ui.add(egui::Slider::new(&mut pts[2].duty, 0..=100).text("D3 %"));
}

fn fan_table_rows(ui: &mut egui::Ui, title: &str, table: &FanTable, color: egui::Color32) {
    ui.horizontal(|ui| {
        dot(ui, color, 8.0);
        ui.label(egui::RichText::new(title).size(13.0).strong().color(TEXT));
    });
    sub_card(ui, |ui| {
        ui.label(egui::RichText::new("CPU").size(11.5).color(ACCENT));
        ui.label(egui::RichText::new(fmt_curve(&table.cpu)).size(12.5).color(TEXT));
        ui.add_space(2.0);
        ui.label(egui::RichText::new("GPU").size(11.5).color(PURPLE));
        ui.label(egui::RichText::new(fmt_curve(&table.gpu)).size(12.5).color(TEXT));
    });
}

// ---------------------------------------------------------------------------
// Pages
// ---------------------------------------------------------------------------

impl App {
    fn sidebar(&mut self, ui: &mut egui::Ui, s: &EcSnapshot) {
        ui.horizontal(|ui| {
            let (logo, _) = ui.allocate_exact_size(egui::vec2(40.0, 40.0), egui::Sense::hover());
            let p = ui.painter().clone();
            p.rect_filled(
                logo.expand(3.0),
                egui::CornerRadius::same(13),
                egui::Color32::from_rgba_unmultiplied(56, 189, 248, 24),
            );
            p.rect_filled(logo, egui::CornerRadius::same(11), egui::Color32::from_rgb(11, 29, 50));
            p.rect_stroke(
                logo,
                egui::CornerRadius::same(11),
                egui::Stroke::new(1.5_f32, ACCENT),
                egui::StrokeKind::Inside,
            );
            p.text(
                logo.center(),
                egui::Align2::CENTER_CENTER,
                "C",
                egui::FontId::proportional(24.0),
                ACCENT,
            );
            ui.add_space(4.0);
            ui.vertical(|ui| {
                ui.label(egui::RichText::new("CLEVO").size(20.0).strong().color(TEXT));
                ui.label(
                    egui::RichText::new("GAMING CONTROL")
                        .size(8.5)
                        .strong()
                        .color(ACCENT),
                );
            });
        });
        ui.add_space(4.0);
        ui.label(
            egui::RichText::new("T1000 · 硬件控制中心")
                .size(11.0)
                .color(MUTED),
        );
        ui.add_space(10.0);
        let (line, _) =
            ui.allocate_exact_size(egui::vec2(ui.available_width(), 1.0), egui::Sense::hover());
        ui.painter().rect_filled(line, egui::CornerRadius::same(0), STROKE);
        ui.painter().rect_filled(
            egui::Rect::from_min_size(line.min, egui::vec2(line.width() * 0.36, 1.0)),
            egui::CornerRadius::same(0),
            ACCENT,
        );
        ui.add_space(10.0);

        let groups: &[(&str, &[Page])] = &[
            ("监控", &[Page::Overview]),
            (
                "性能",
                &[Page::Power, Page::Tuning, Page::Gpu, Page::Cooling],
            ),
            (
                "外设",
                &[Page::Keyboard, Page::Display, Page::Audio, Page::Network],
            ),
            ("系统", &[Page::Hardware, Page::Diagnostics]),
        ];
        for (gi, (group, pages)) in groups.iter().enumerate() {
            if gi > 0 {
                ui.add_space(8.0);
            }
            ui.label(
                egui::RichText::new(*group)
                    .size(10.5)
                    .strong()
                    .color(egui::Color32::from_rgb(84, 116, 154)),
            );
            ui.add_space(1.0);
            for &page in *pages {
                let selected = self.page == page;
                let (rect, resp) = ui.allocate_exact_size(
                    egui::vec2(ui.available_width(), 34.0),
                    egui::Sense::click(),
                );
                let hovered = resp.hovered();
                let p = ui.painter().clone();
                if selected {
                    p.rect_filled(
                        rect,
                        egui::CornerRadius::same(9),
                        egui::Color32::from_rgb(13, 41, 68),
                    );
                    p.rect_stroke(
                        rect,
                        egui::CornerRadius::same(9),
                        egui::Stroke::new(
                            1.0_f32,
                            egui::Color32::from_rgba_unmultiplied(56, 189, 248, 150),
                        ),
                        egui::StrokeKind::Inside,
                    );
                    let bar = egui::Rect::from_min_size(
                        egui::pos2(rect.left() + 1.0, rect.center().y - 9.0),
                        egui::vec2(3.0, 18.0),
                    );
                    p.rect_filled(bar, egui::CornerRadius::same(2), ACCENT);
                    p.circle_filled(
                        egui::pos2(rect.left() + 17.0, rect.center().y),
                        5.0,
                        egui::Color32::from_rgba_unmultiplied(56, 189, 248, 55),
                    );
                    p.circle_filled(
                        egui::pos2(rect.left() + 17.0, rect.center().y),
                        2.4,
                        ACCENT,
                    );
                } else if hovered {
                    p.rect_filled(
                        rect,
                        egui::CornerRadius::same(9),
                        egui::Color32::from_rgb(13, 24, 40),
                    );
                    p.circle_filled(
                        egui::pos2(rect.left() + 17.0, rect.center().y),
                        2.2,
                        egui::Color32::from_rgb(76, 112, 152),
                    );
                } else {
                    p.circle_filled(
                        egui::pos2(rect.left() + 17.0, rect.center().y),
                        1.8,
                        egui::Color32::from_rgb(52, 76, 106),
                    );
                }
                p.text(
                    egui::pos2(rect.left() + 31.0, rect.center().y),
                    egui::Align2::LEFT_CENTER,
                    page.title(),
                    egui::FontId::proportional(13.5),
                    if selected {
                        egui::Color32::WHITE
                    } else if hovered {
                        TEXT
                    } else {
                        MUTED
                    },
                );
                if resp.clicked() {
                    self.page = page;
                }
            }
        }

        ui.with_layout(egui::Layout::bottom_up(egui::Align::Min), |ui| {
            ui.label(
                egui::RichText::new("v0.3.1 · PawnIO + CLEVO WMI")
                    .size(10.0)
                    .color(egui::Color32::from_rgb(84, 108, 140)),
            );
            ui.add_space(6.0);
            egui::Frame::NONE
                .fill(CARD_SOFT)
                .stroke(egui::Stroke::new(1.0_f32, STROKE))
                .corner_radius(10)
                .inner_margin(egui::Margin::same(10))
                .show(ui, |ui| {
                    ui.set_width(ui.available_width());
                    ui.horizontal(|ui| {
                        let (txt, col) = if s.available {
                            ("EC LINK", GOOD)
                        } else {
                            ("EC OFFLINE", WARN)
                        };
                        dot(ui, col, 8.0);
                        ui.label(egui::RichText::new(txt).size(11.5).strong().color(col));
                        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                            ui.label(egui::RichText::new("PAWNIO").size(9.0).color(MUTED));
                        });
                    });
                    ui.add_space(1.0);
                    let (txt, col) = if self.elevated {
                        ("管理员权限已启用", GOOD)
                    } else {
                        ("未提权 · 请以管理员身份运行", WARN)
                    };
                    ui.label(egui::RichText::new(txt).size(10.5).color(col));
                });
            ui.add_space(4.0);
        });
    }

    fn page_overview(&mut self, ui: &mut egui::Ui, s: &EcSnapshot, shared: &Shared) {
        let w4 = kpi_width(ui, 4);
        ui.horizontal_wrapped(|ui| {
            kpi_tile(
                ui,
                w4,
                "CPU 温度",
                &fmt_temp(s.cpu_temp_c),
                "EC 0x07 传感器",
                temp_color(s.cpu_temp_c),
            );
            let cpu_fan = fmt_u(s.cpu_fan_rpm, " RPM");
            let cpu_fan_sub = format!(
                "占空比 {}",
                fmt_u(s.cpu_fan_duty.map(|d| d as u32), "%")
            );
            kpi_tile(
                ui,
                w4,
                "CPU 风扇",
                &cpu_fan,
                &cpu_fan_sub,
                fan_color(s.cpu_fan_rpm),
            );
            let gpu_temp = match s.gpu_temp_c {
                Some(t) => format!("{t} °C"),
                None => "—".into(),
            };
            kpi_tile(
                ui,
                w4,
                "GPU 温度",
                &gpu_temp,
                "NVML 实时",
                gpu_temp_color(s.gpu_temp_c),
            );
            let gpu_fan = fmt_u(s.gpu_fan_rpm, " RPM");
            let gpu_fan_sub = format!(
                "占空比 {}",
                fmt_u(s.gpu_fan_duty.map(|d| d as u32), "%")
            );
            kpi_tile(
                ui,
                w4,
                "GPU 风扇",
                &gpu_fan,
                &gpu_fan_sub,
                fan_color(s.gpu_fan_rpm),
            );
        });
        ui.add_space(10.0);

        card(ui, |ui| {
            card_header(ui, "实时遥测", Some("每 2 秒刷新"), ACCENT);
            ui.add_space(6.0);
            ui.columns(2, |cols| {
                let c = &mut cols[0];
                c.label(egui::RichText::new("CPU").size(12.0).strong().color(ACCENT));
                kv_row(c, "频率", &fmt_f(s.cpu_freq_mhz, 0, " MHz"), TEXT);
                kv_row(c, "功率", &fmt_f(s.cpu_power_w, 1, " W"), TEXT);
                kv_row(c, "电压", &fmt_f(s.cpu_voltage_v, 2, " V"), TEXT);
                kv_row(
                    c,
                    "利用率",
                    &fmt_u(s.cpu_util_pct.map(|v| v as u32), "%"),
                    TEXT,
                );
                c.add_space(3.0);
                progress(
                    c,
                    s.cpu_util_pct.unwrap_or(0) as f32 / 100.0,
                    ACCENT,
                    5.0,
                );

                let c = &mut cols[1];
                c.label(egui::RichText::new("GPU").size(12.0).strong().color(PURPLE));
                kv_row(c, "核心频率", &fmt_u(s.gpu_freq_mhz, " MHz"), TEXT);
                kv_row(c, "显存频率", &fmt_u(s.gpu_mem_freq_mhz, " MHz"), TEXT);
                let gpu_power_volt = format!(
                    "{} / {}",
                    fmt_f(s.gpu_power_w, 1, " W"),
                    fmt_f(s.gpu_voltage_v, 2, " V")
                );
                kv_row(c, "功率 / 电压", &gpu_power_volt, TEXT);
                let gpu_tu = match s.gpu_temp_c {
                    Some(t) => format!("{t} °C"),
                    None => "—".into(),
                };
                kv_row(
                    c,
                    "温度 / 占用",
                    &format!("{} / {}", gpu_tu, fmt_u(s.gpu_util_pct, "%")),
                    TEXT,
                );
                c.add_space(3.0);
                progress(
                    c,
                    s.gpu_util_pct.unwrap_or(0) as f32 / 100.0,
                    PURPLE,
                    5.0,
                );
            });
        });
        ui.add_space(10.0);

        card(ui, |ui| {
            card_header(ui, "内存与存储", Some("容量 · 频率 · 电压 · 温度"), PURPLE);
            ui.add_space(6.0);
            let mem_txt = match (s.mem_used_pct, s.mem_total_mb) {
                (Some(u), Some(t)) => format!("{u}% · {:.1} GB", t as f32 / 1024.0),
                (Some(u), None) => format!("{u}%"),
                (None, Some(t)) => format!("— · {:.1} GB", t as f32 / 1024.0),
                (None, None) => "—".into(),
            };
            let ram_hw = ram_speed_voltage_text(&s.inventory.memory);
            let disk_txt = if shared.disks.is_empty() {
                "—".to_string()
            } else {
                shared
                    .disks
                    .iter()
                    .map(|d| {
                        let t = d
                            .temperature_c
                            .map(|v| format!("{v} °C"))
                            .unwrap_or_else(|| "—".into());
                        format!("{} {}", clean_field(&d.bus), t)
                    })
                    .collect::<Vec<_>>()
                    .join(" · ")
            };
            ui.horizontal_wrapped(|ui| {
                ui.label(egui::RichText::new("内存").size(12.0).color(MUTED));
                ui.label(
                    egui::RichText::new(format!("{mem_txt}  ·  {ram_hw}"))
                        .size(13.5)
                        .strong()
                        .color(TEXT),
                );
                ui.add_space(22.0);
                ui.label(egui::RichText::new("磁盘").size(12.0).color(MUTED));
                ui.label(
                    egui::RichText::new(disk_txt)
                        .size(13.5)
                        .strong()
                        .color(TEXT),
                );
            });
        });
        ui.add_space(10.0);

        card(ui, |ui| {
            card_header(ui, "趋势", Some("最近 60 秒 · 0.5 秒采样"), GOOD);
            ui.add_space(6.0);
            ui.columns(2, |cols| {
                sparkline_card(&mut cols[0], "CPU 温度", " °C", &self.history.cpu_temp, ACCENT);
                sparkline_card(&mut cols[1], "GPU 温度", " °C", &self.history.gpu_temp, PURPLE);
            });
            ui.add_space(8.0);
            ui.columns(2, |cols| {
                sparkline_card(&mut cols[0], "CPU 风扇", " RPM", &self.history.cpu_fan, GOOD);
                sparkline_card(&mut cols[1], "GPU 风扇", " RPM", &self.history.gpu_fan, GOOD);
            });
        });
        ui.add_space(10.0);

        card(ui, |ui| {
            card_header(ui, "电池与供电", None, GOOD);
            ui.add_space(6.0);
            let pct = s.battery_percent;
            ui.horizontal(|ui| {
                let pct_txt = match pct {
                    Some(p) => format!("{p}%"),
                    None => "—".into(),
                };
                let pct_col = match pct {
                    Some(p) if p <= 15 => WARN,
                    Some(_) => TEXT,
                    None => MUTED,
                };
                ui.label(egui::RichText::new(pct_txt).size(30.0).strong().color(pct_col));
                ui.vertical(|ui| {
                    let (src, col) = match (s.ac_online, s.battery_charging) {
                        (Some(true), Some(true)) => ("已接通电源 · 充电中", GOOD),
                        (Some(true), _) => ("已接通电源", GOOD),
                        (Some(false), _) => ("电池供电", WARN),
                        _ => ("电源状态 —", MUTED),
                    };
                    ui.horizontal(|ui| {
                        dot(ui, col, 8.0);
                        ui.label(egui::RichText::new(src).size(13.0).strong().color(col));
                    });
                    ui.label(
                        egui::RichText::new(match pct {
                            Some(_) => "电池电量（EC 0x38）",
                            None => "电池电量未上报",
                        })
                        .size(11.0)
                        .color(MUTED),
                    );
                });
            });
            ui.add_space(4.0);
            progress(
                ui,
                pct.unwrap_or(0) as f32 / 100.0,
                if s.ac_online == Some(true) { GOOD } else { ACCENT },
                8.0,
            );
            ui.add_space(8.0);
            let volt = match s.battery_voltage_mv {
                Some(mv) => format!("{:.2} V", mv as f32 / 1000.0),
                None => "—".into(),
            };
            kv_row(ui, "电池电压", &volt, TEXT);
            kv_row(
                ui,
                "型号 / 化学",
                &format!(
                    "{} / {}",
                    opt_text(s.battery_model.as_deref()),
                    opt_text(s.battery_chemistry.as_deref())
                ),
                TEXT,
            );
            let health = match battery_health(s) {
                Some(h) => format!("{h:.1}%"),
                None => "—".into(),
            };
            kv_row(ui, "健康度", &health, TEXT);
            kv_row(
                ui,
                "电源模式",
                &opt_map(s.power_mode.map(power_mode_name)),
                TEXT,
            );
            kv_row(
                ui,
                "风扇模式",
                &opt_map(s.fan_mode.map(fan_mode_name)),
                TEXT,
            );
            let wifi_radio = shared.radios.iter().find(|r| r.kind == "wifi").map(|r| r.on);
            let bt_radio = shared
                .radios
                .iter()
                .find(|r| r.kind == "bluetooth")
                .map(|r| r.on);
            let wifi_state = wifi_radio.or(s.wifi_on);
            let (wifi_txt, wifi_col) = if wifi_radio.is_some() {
                let bt_txt = match bt_radio {
                    Some(true) => "蓝牙 开",
                    Some(false) => "蓝牙 关",
                    None => "蓝牙 —",
                };
                (
                    format!("{} · {}", fmt_bool(wifi_state, "WiFi 开", "WiFi 关"), bt_txt),
                    if wifi_state == Some(true) { GOOD } else { MUTED },
                )
            } else {
                (
                    fmt_bool(wifi_state, "WiFi 开", "WiFi 关"),
                    match wifi_state {
                        Some(true) => GOOD,
                        _ => MUTED,
                    },
                )
            };
            kv_row(ui, "无线网络", &wifi_txt, wifi_col);
        });
        ui.add_space(10.0);

        card(ui, |ui| {
            card_header(ui, "硬件摘要", None, PURPLE);
            ui.add_space(6.0);
            let inv = &s.inventory;
            let cpu = if inv.cpu_name.trim().is_empty() {
                "—".to_string()
            } else if inv.cpu_cores > 0 {
                format!(
                    "{} · {} 核 / {} 线程",
                    inv.cpu_name.trim(),
                    inv.cpu_cores,
                    inv.cpu_threads
                )
            } else {
                inv.cpu_name.trim().to_string()
            };
            let gpus = if inv.gpus.is_empty() {
                "—".to_string()
            } else {
                inv.gpus
                    .iter()
                    .map(|g| g.name.trim().to_string())
                    .filter(|n| !n.is_empty())
                    .collect::<Vec<String>>()
                    .join("  /  ")
            };
            let gpus = if gpus.is_empty() { "—".to_string() } else { gpus };
            let mem_sum: u32 = inv.memory.iter().map(|m| m.capacity_gb).sum();
            let ram = match (s.mem_total_mb, mem_sum) {
                (Some(t), _) if t > 0 => format!("{:.1} GB", t as f32 / 1024.0),
                (_, tot) if tot > 0 => format!("{tot} GB"),
                _ => "—".into(),
            };
            let disp = match inv.displays.first() {
                Some(d) if d.width > 0 && d.height > 0 => {
                    let mut t = format!("{} × {}", d.width, d.height);
                    if d.refresh_hz > 0 {
                        let _ = write!(t, " · {} Hz", d.refresh_hz);
                    }
                    t
                }
                Some(d) => format!(
                    "{} {}",
                    clean_field(&d.manufacturer),
                    clean_field(&d.product)
                ),
                None => "—".into(),
            };
            let bright = fmt_u(s.brightness_pct.map(|v| v as u32), "%");
            ui.columns(2, |cols| {
                kv_block(&mut cols[0], "处理器", &cpu, TEXT);
                kv_block(&mut cols[0], "内存", &ram, TEXT);
                kv_block(&mut cols[0], "亮度", &bright, TEXT);
                kv_block(&mut cols[1], "显卡", &gpus, TEXT);
                kv_block(&mut cols[1], "显示屏", &disp, TEXT);
            });
        });
        ui.add_space(10.0);
    }

    fn page_gpu(
        &mut self,
        ui: &mut egui::Ui,
        pending: bool,
        tx: &Sender<Command>,
        shared: &Shared,
    ) {
        let gpu_stuck_p0 = shared.snapshot.gpu_power_w.unwrap_or(0.0) > 20.0
            && shared.snapshot.gpu_util_pct.unwrap_or(0) <= 5
            && shared.snapshot.gpu_mem_freq_mhz.unwrap_or(0) >= 3500;
        if gpu_stuck_p0 {
            let pwr = shared.snapshot.gpu_power_w.unwrap_or(0.0);
            let mem = shared.snapshot.gpu_mem_freq_mhz.unwrap_or(0);
            let core = shared.snapshot.gpu_freq_mhz.unwrap_or(0);
            card(ui, |ui| {
                egui::Frame::group(ui.style())
                    .fill(egui::Color32::from_rgb(52, 32, 32))
                    .stroke(egui::Stroke::new(1.0_f32, DANGER))
                    .corner_radius(10)
                    .inner_margin(egui::Margin::same(12))
                    .show(ui, |ui| {
                        ui.set_width(ui.available_width());
                        ui.horizontal(|ui| {
                            dot(ui, DANGER, 8.0);
                            ui.label(
                                egui::RichText::new(format!(
                                    "检测到 GPU 待机功耗异常：{pwr:.1} W（P0 卡住，显存 {mem} MHz，核心 {core} MHz）"
                                ))
                                .size(13.0)
                                .strong()
                                .color(DANGER),
                            );
                        });
                        ui.add_space(4.0);
                        ui.label(
                            egui::RichText::new("Pascal Optimus 驱动在开机/睡眠唤醒后偶发停在 P0（显存锁 4006MHz），待机约 32W。点右侧按钮只重启独显设备即可恢复 P8/6W，无需重启 Windows。")
                                .size(11.5)
                                .color(egui::Color32::from_rgb(246, 214, 214)),
                        );
                        ui.add_space(6.0);
                        if primary_button(ui, "重启独显设备修复").clicked() && !pending {
                            let _ = tx.send(Command::ResetGpuDevice);
                        }
                    });
            });
            ui.add_space(10.0);
        }
        let oc = &shared.overclock;
        let (core_min, core_max, mem_min, mem_max) = gpu_offset_ranges(shared.gpu_limits);
        let offsets_supported = shared.gpu_limits.is_some();

        card(ui, |ui| {
            card_header(ui, "GPU 频率偏移（超频）", Some("NVML P0 Clock Offsets"), PURPLE);
            ui.add_space(6.0);
            ui.horizontal_wrapped(|ui| {
                ui.label(egui::RichText::new("显卡").size(12.0).color(MUTED));
                ui.label(
                    egui::RichText::new(oc.gpu_name.as_deref().unwrap_or("—"))
                        .size(13.0)
                        .strong()
                        .color(TEXT),
                );
                ui.label(egui::RichText::new("驱动").size(12.0).color(MUTED));
                ui.label(
                    egui::RichText::new(oc.gpu_driver.as_deref().unwrap_or("—"))
                        .size(13.0)
                        .strong()
                        .color(TEXT),
                );
            });
            ui.add_space(4.0);
            kv_row(
                ui,
                "当前已应用偏移",
                &fmt_offsets(shared.gpu_offsets),
                if shared.gpu_offsets.is_some() { GOOD } else { MUTED },
            );
            let limits_txt = match shared.gpu_limits {
                Some(((c_lo, c_hi), (m_lo, m_hi))) => format!(
                    "核心 {c_lo:+}..{c_hi:+} · 显存 {m_lo:+}..{m_hi:+} MHz"
                ),
                None => "—".into(),
            };
            kv_row(ui, "NVML 允许范围", &limits_txt, TEXT);
            kv_row(ui, "vBIOS", oc.gpu_vbios.as_deref().unwrap_or("—"), TEXT);
            let power_txt = match (
                oc.gpu_power_limit_w.or(oc.gpu_default_power_limit_w),
                oc.gpu_max_power_limit_w,
            ) {
                (Some(cur), Some(max)) => format!("{cur} W（上限 {max} W）"),
                (Some(cur), None) => format!("{cur} W"),
                _ => "—".to_string(),
            };
            kv_row(ui, "GPU 功耗限制", &power_txt, TEXT);
            let (sup_txt, sup_col) = if offsets_supported {
                ("可用（写入需管理员权限）", GOOD)
            } else if oc.notes.is_empty() {
                ("正在探测…", MUTED)
            } else {
                ("不可用 / 未检测到", WARN)
            };
            kv_row(ui, "频率偏移接口", sup_txt, sup_col);
            ui.add_space(8.0);

            egui::Frame::group(ui.style())
                .fill(egui::Color32::from_rgb(50, 30, 30))
                .stroke(egui::Stroke::new(1.0_f32, DANGER))
                .corner_radius(10)
                .inner_margin(egui::Margin::same(12))
                .show(ui, |ui| {
                    ui.set_width(ui.available_width());
                    ui.horizontal(|ui| {
                        dot(ui, DANGER, 8.0);
                        ui.label(
                            egui::RichText::new("风险提示")
                                .size(12.5)
                                .strong()
                                .color(DANGER),
                        );
                    });
                    ui.add_space(2.0);
                    ui.label(
                        egui::RichText::new("超频仅本次运行有效，重启自动恢复；建议每次 +50 MHz 逐步测试游戏/渲染稳定性，出现花屏/驱动重置立即点“恢复默认”。显存偏移过高更易不稳定。")
                            .size(12.0)
                            .color(egui::Color32::from_rgb(244, 200, 200)),
                    );
                });
            ui.add_space(8.0);

            ui.spacing_mut().slider_width = (ui.available_width() - 96.0).max(160.0);

            ui.horizontal(|ui| {
                ui.label(
                    egui::RichText::new(format!(
                        "核心偏移  {:+} MHz",
                        self.gpu_core.round() as i32
                    ))
                    .size(13.0)
                    .strong()
                    .color(TEXT),
                );
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    ui.label(
                        egui::RichText::new(format!(
                            "界面范围 {core_min:+}..{core_max:+} MHz"
                        ))
                        .size(11.0)
                        .color(MUTED),
                    );
                });
            });
            let core_resp = ui.add(
                egui::Slider::new(&mut self.gpu_core, core_min as f32..=core_max as f32)
                    .step_by(5.0)
                    .suffix(" MHz"),
            );
            if core_resp.changed() {
                self.gpu_dirty = true;
            }
            ui.add_space(4.0);
            ui.horizontal(|ui| {
                ui.label(
                    egui::RichText::new(format!(
                        "显存偏移  {:+} MHz",
                        self.gpu_mem.round() as i32
                    ))
                    .size(13.0)
                    .strong()
                    .color(TEXT),
                );
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    ui.label(
                        egui::RichText::new(format!(
                            "界面范围 {mem_min:+}..{mem_max:+} MHz"
                        ))
                        .size(11.0)
                        .color(MUTED),
                    );
                });
            });
            let mem_resp = ui.add(
                egui::Slider::new(&mut self.gpu_mem, mem_min as f32..=mem_max as f32)
                    .step_by(5.0)
                    .suffix(" MHz"),
            );
            if mem_resp.changed() {
                self.gpu_dirty = true;
            }
            ui.label(
                egui::RichText::new("NVML 实际范围 -200..+1200 / -2000..+2000 MHz；界面已按 OEM 建议限制为 -200..+700 / -300..+300 MHz。")
                    .size(11.0)
                    .color(MUTED),
            );
            ui.add_space(8.0);

            let cur_core = self.gpu_core.round() as i32;
            ui.horizontal_wrapped(|ui| {
                ui.label(egui::RichText::new("核心预设").size(12.0).color(MUTED));
                for v in [0i32, 50, 100, 200] {
                    let label = if v == 0 {
                        "默认 0".to_string()
                    } else {
                        format!("+{v}")
                    };
                    if chip(ui, &label, cur_core == v).clicked() {
                        self.gpu_core = v as f32;
                        self.gpu_dirty = true;
                    }
                }
            });
            let cur_mem = self.gpu_mem.round() as i32;
            ui.horizontal_wrapped(|ui| {
                ui.label(egui::RichText::new("显存预设").size(12.0).color(MUTED));
                for v in [0i32, 100, 200] {
                    let label = if v == 0 {
                        "默认 0".to_string()
                    } else {
                        format!("+{v}")
                    };
                    if chip(ui, &label, cur_mem == v).clicked() {
                        self.gpu_mem = v as f32;
                        self.gpu_dirty = true;
                    }
                }
            });
            ui.add_space(8.0);

            ui.horizontal_wrapped(|ui| {
                if primary_button(ui, "应用超频").clicked() && !pending {
                    let _ = tx.send(Command::GpuOffsets {
                        core: self.gpu_core.round() as i32,
                        mem: self.gpu_mem.round() as i32,
                    });
                    self.gpu_dirty = false;
                }
                if ghost_button(ui, "恢复默认 (0/0)").clicked() && !pending {
                    let _ = tx.send(Command::GpuResetOffsets);
                    self.gpu_core = 0.0;
                    self.gpu_mem = 0.0;
                    self.gpu_dirty = false;
                }
                ui.label(
                    egui::RichText::new(format!(
                        "待应用目标：核心 {:+} MHz / 显存 {:+} MHz",
                        self.gpu_core.round() as i32,
                        self.gpu_mem.round() as i32
                    ))
                    .size(11.5)
                    .color(if self.gpu_dirty { WARN } else { MUTED }),
                );
            });

            ui.add_space(8.0);
            ui.separator();
            ui.add_space(4.0);
            ui.label(
                egui::RichText::new("接口探测与限制说明")
                    .size(12.0)
                    .strong()
                    .color(MUTED),
            );
            if oc.notes.is_empty() {
                ui.label(
                    egui::RichText::new("正在探测 GPU 调校接口…")
                        .size(11.5)
                        .color(MUTED),
                );
            } else {
                for note in &oc.notes {
                    ui.label(
                        egui::RichText::new(format!("· {note}"))
                            .size(11.5)
                            .color(MUTED),
                    );
                }
            }
        });
        ui.add_space(10.0);

        let gp = &shared.gpu_power;
        let oc = &shared.overclock;
        card(ui, |ui| {
            card_header(
                ui,
                "GPU 功耗覆盖（vBIOS Override）",
                Some("驱动注册表 vbios · 重启生效"),
                ACCENT,
            );
            ui.add_space(6.0);
            let state_txt = if !gp.supported {
                "未检测到 GTX 1070 驱动注册表键".to_string()
            } else if gp.override_active {
                match gp.override_watts {
                    Some(w) => format!("已写入 {w} W 覆盖（不写 EEPROM）"),
                    None => "已写入自定义/未知覆盖".to_string(),
                }
            } else {
                "未启用（EEPROM 官方 90W 兜底）".to_string()
            };
            kv_row(
                ui,
                "覆盖状态",
                &state_txt,
                if gp.override_active { GOOD } else { MUTED },
            );
            let cur_limit = oc.gpu_power_limit_w.or(oc.gpu_default_power_limit_w);
            let cur_txt = match cur_limit {
                Some(w) => format!("{w} W"),
                None => "—".to_string(),
            };
            kv_row(ui, "当前驱动功耗上限", &cur_txt, TEXT);
            kv_row(ui, "运行 vBIOS", oc.gpu_vbios.as_deref().unwrap_or("—"), TEXT);
            if let Some(len) = gp.override_len {
                kv_row(ui, "覆盖镜像大小", &format!("{len} 字节"), MUTED);
            }
            if gp.override_active {
                if let (Some(w), Some(cur)) = (gp.override_watts, cur_limit) {
                    if w != cur {
                        ui.add_space(4.0);
                        ui.label(
                            egui::RichText::new(format!(
                                "已写入 {w}W 覆盖，但当前驱动仍按 {cur}W 运行：请重启 Windows 后生效。"
                            ))
                            .size(12.0)
                            .strong()
                            .color(WARN),
                        );
                    } else {
                        ui.add_space(4.0);
                        ui.label(
                            egui::RichText::new(format!("{w}W 覆盖已生效。"))
                                .size(12.0)
                                .strong()
                                .color(GOOD),
                        );
                    }
                }
            } else if let Some(cur) = cur_limit {
                if cur != 90 {
                    ui.add_space(4.0);
                    ui.label(
                        egui::RichText::new(format!(
                            "覆盖已移除，当前驱动仍按 {cur}W 运行：请重启 Windows 回到 EEPROM 90W 兜底。"
                        ))
                        .size(12.0)
                        .strong()
                        .color(WARN),
                    );
                }
            }
            ui.add_space(8.0);
            ui.horizontal_wrapped(|ui| {
                ui.label(egui::RichText::new("TDP 档位").size(12.0).color(MUTED));
                for w in gpu_power::WATTS {
                    let active = self.gpu_power_watts == w;
                    if chip(ui, &format!("{w}W"), active).clicked() {
                        self.gpu_power_watts = w;
                        self.gpu_power_dirty = true;
                    }
                }
            });
            ui.label(
                egui::RichText::new("60–75W 降温/安静档 · 80–100W 日常均衡档 · 105W+ 性能档（更热，150W 适配器余量小）")
                    .size(11.5)
                    .color(MUTED),
            );
            ui.label(
                egui::RichText::new("建议：太热时切 60/70W；日常用 90 或 100W；105W 以上先确认散热和电源适配器。")
                    .size(11.5)
                    .color(MUTED),
            );
            ui.add_space(8.0);
            ui.horizontal_wrapped(|ui| {
                if primary_button(ui, &format!("应用 {}W 覆盖（重启生效）", self.gpu_power_watts)).clicked()
                    && !pending
                    && gp.supported
                {
                    let _ = tx.send(Command::GpuPowerOverride(self.gpu_power_watts));
                    self.gpu_power_dirty = false;
                }
                if ghost_button(ui, "移除覆盖（回 90W EEPROM）").clicked() && !pending && gp.supported {
                    let _ = tx.send(Command::GpuPowerOverrideRemove);
                    self.gpu_power_dirty = false;
                }
                if !self.elevated {
                    ui.label(egui::RichText::new("需要管理员权限").size(11.5).color(WARN));
                }
            });
            ui.add_space(8.0);
            egui::Frame::group(ui.style())
                .fill(egui::Color32::from_rgb(48, 40, 24))
                .stroke(egui::Stroke::new(1.0_f32, WARN))
                .corner_radius(10)
                .inner_margin(egui::Margin::same(12))
                .show(ui, |ui| {
                    ui.set_width(ui.available_width());
                    ui.label(
                        egui::RichText::new("说明：功耗覆盖只在 Windows 驱动加载时生效，不改写显卡 EEPROM；官方 90W ROM 保留为安全兜底。重启 Windows 后切换；请勿同时运行 Afterburner / mVolt 的曲线锁。")
                            .size(11.5)
                            .color(egui::Color32::from_rgb(246, 226, 190)),
                    );
                });
            for note in &gp.notes {
                ui.label(
                    egui::RichText::new(format!("· {note}"))
                        .size(11.5)
                        .color(MUTED),
                );
            }
        });
        ui.add_space(10.0);
    }

    fn page_tuning(
        &mut self,
        ui: &mut egui::Ui,
        pending: bool,
        tx: &Sender<Command>,
        shared: &Shared,
    ) {
        let xtu = &shared.xtu;
        let oc = &shared.overclock;
        card(ui, |ui| {
            card_header(
                ui,
                "CPU 调校（MSR / XTU 风格）",
                Some("PawnIO MSR · 0x610 / 0x1AD / 0x150"),
                ACCENT,
            );
            ui.add_space(6.0);
            ui.horizontal_wrapped(|ui| {
                ui.label(egui::RichText::new("处理器").size(12.0).color(MUTED));
                ui.label(
                    egui::RichText::new(xtu.cpu_name.as_deref().unwrap_or("—"))
                        .size(13.0)
                        .strong()
                        .color(TEXT),
                );
                ui.label(egui::RichText::new("XTU3SERVICE").size(12.0).color(MUTED));
                if xtu.service_running {
                    chip(ui, "运行中", true);
                } else {
                    ui.label(
                        egui::RichText::new("未运行 / 不依赖")
                            .size(12.0)
                            .strong()
                            .color(MUTED),
                    );
                }
            });
            ui.add_space(4.0);
            ui.horizontal_wrapped(|ui| {
                ui.label(egui::RichText::new("能力").size(12.0).color(MUTED));
                if xtu.supports_pl {
                    chip(ui, "功耗墙可调", true);
                } else {
                    ui.label(
                        egui::RichText::new("功耗墙不可调")
                            .size(12.0)
                            .color(MUTED),
                    );
                }
                if xtu.supports_ratio {
                    chip(ui, "倍频可调", true);
                } else {
                    ui.label(egui::RichText::new("倍频不可调").size(12.0).color(MUTED));
                }
                if xtu.supports_voltage {
                    chip(ui, "电压偏移可调", true);
                } else {
                    ui.label(
                        egui::RichText::new("电压偏移不可调")
                            .size(12.0)
                            .color(MUTED),
                    );
                }
            });
            ui.add_space(6.0);

            if !xtu.available {
                egui::Frame::group(ui.style())
                    .fill(egui::Color32::from_rgb(48, 36, 22))
                    .stroke(egui::Stroke::new(1.0_f32, WARN))
                    .corner_radius(10)
                    .inner_margin(egui::Margin::same(12))
                    .show(ui, |ui| {
                        ui.set_width(ui.available_width());
                        ui.label(
                            egui::RichText::new("CPU 调校不可用（需要管理员权限与 PawnIO 驱动）")
                                .size(13.0)
                                .strong()
                                .color(WARN),
                        );
                        for note in &xtu.notes {
                            ui.label(
                                egui::RichText::new(format!("· {note}"))
                                    .size(11.5)
                                    .color(MUTED),
                            );
                        }
                    });
                return;
            }

            if !xtu.notes.is_empty() {
                ui.label(
                    egui::RichText::new("说明")
                        .size(12.0)
                        .strong()
                        .color(MUTED),
                );
                for note in &xtu.notes {
                    ui.label(
                        egui::RichText::new(format!("· {note}"))
                            .size(11.0)
                            .color(MUTED),
                    );
                }
            }
            ui.add_space(8.0);
            ui.separator();
            ui.add_space(4.0);

            if xtu.supports_pl {
                ui.label(
                    egui::RichText::new("功耗墙（MSR 0x610）")
                        .size(13.0)
                        .strong()
                        .color(TEXT),
                );
                ui.add_space(2.0);
                ui.spacing_mut().slider_width = (ui.available_width() - 96.0).max(160.0);
                let def1 = xtu.default_pl1_w.unwrap_or(45.0);
                let def2 = xtu.default_pl2_w.unwrap_or(68.0);
                ui.label(
                    egui::RichText::new(format!(
                        "PL1 长时功耗  {:.0} W（默认 {:.0} W）",
                        self.cpu_pl1, def1
                    ))
                    .size(12.5)
                    .strong()
                    .color(TEXT),
                );
                if ui
                    .add(
                        egui::Slider::new(&mut self.cpu_pl1, 5.0..=65.0)
                            .step_by(1.0)
                            .suffix(" W"),
                    )
                    .changed()
                {
                    self.cpu_dirty = true;
                }
                ui.label(
                    egui::RichText::new(format!(
                        "PL2 短时功耗  {:.0} W（默认 {:.0} W）",
                        self.cpu_pl2, def2
                    ))
                    .size(12.5)
                    .strong()
                    .color(TEXT),
                );
                if ui
                    .add(
                        egui::Slider::new(&mut self.cpu_pl2, 5.0..=90.0)
                            .step_by(1.0)
                            .suffix(" W"),
                    )
                    .changed()
                {
                    self.cpu_dirty = true;
                }
                let pl1v = self.cpu_pl1.round() as u32;
                let pl2v = self.cpu_pl2.round() as u32;
                if pl2v < pl1v {
                    ui.label(
                        egui::RichText::new(format!(
                            "警告：PL2（{pl2v} W）不能低于 PL1（{pl1v} W），请调高 PL2 或降低 PL1。"
                        ))
                        .size(12.0)
                        .strong()
                        .color(WARN),
                    );
                }
                ui.add_space(4.0);
                ui.horizontal_wrapped(|ui| {
                    if primary_button(ui, "应用功耗墙").clicked() && !pending {
                        let _ = tx.send(Command::CpuPowerLimits {
                            pl1: pl1v,
                            pl2: pl2v,
                        });
                        self.cpu_dirty = false;
                    }
                    if ghost_button(ui, "恢复默认功耗墙").clicked() && !pending {
                        let _ = tx.send(Command::CpuPowerLimitsReset);
                        self.cpu_dirty = false;
                    }
                    if self.cpu_dirty {
                        ui.label(
                            egui::RichText::new("有未应用的修改")
                                .size(11.5)
                                .color(WARN),
                        );
                    }
                });
                ui.add_space(6.0);
                ui.separator();
                ui.add_space(4.0);
            }

            ui.label(
                egui::RichText::new("Turbo Ratio Limits（MSR 0x1AD）")
                    .size(13.0)
                    .strong()
                    .color(TEXT),
            );
            if xtu.supports_ratio {
                let rmin = xtu.ratio_min.unwrap_or(8);
                let rmax = xtu.ratio_max.unwrap_or(50).max(rmin);
                for i in 0..6 {
                    let v = self.cpu_ratios[i];
                    ui.label(
                        egui::RichText::new(format!(
                            "{} 核上限: {} ({:.1} GHz)",
                            i + 1,
                            v,
                            v as f32 / 10.0
                        ))
                        .size(12.5)
                        .strong()
                        .color(TEXT),
                    );
                    if ui
                        .add(
                            egui::Slider::new(&mut self.cpu_ratios[i], rmin..=rmax)
                                .step_by(1.0)
                                .suffix(" x"),
                        )
                        .changed()
                    {
                        self.cpu_dirty = true;
                    }
                }
                ui.label(
                    egui::RichText::new(
                        "倍频超频仅本次运行有效，重启恢复；建议逐步 +1 倍频并压力测试稳定性，高倍频受温度/功耗墙影响。",
                    )
                    .size(11.5)
                    .color(MUTED),
                );
                ui.add_space(4.0);
                ui.horizontal_wrapped(|ui| {
                    if primary_button(ui, "应用倍频上限").clicked() && !pending {
                        let _ = tx.send(Command::CpuTurboRatios {
                            ratios: self.cpu_ratios,
                        });
                        self.cpu_dirty = false;
                    }
                    if ghost_button(ui, "恢复默认倍频").clicked() && !pending {
                        let _ = tx.send(Command::CpuTurboRatiosReset);
                        self.cpu_dirty = false;
                    }
                });
            } else {
                ui.label(
                    egui::RichText::new(
                        "当前 BIOS/MSR 不允许写入倍频上限（需 BIOS 解锁 CPU 超频）",
                    )
                    .size(12.0)
                    .color(MUTED),
                );
            }
            ui.add_space(6.0);
            ui.separator();
            ui.add_space(4.0);

            ui.label(
                egui::RichText::new("核心电压偏移（MSR 0x150 OC Mailbox）")
                    .size(13.0)
                    .strong()
                    .color(TEXT),
            );
            if xtu.supports_voltage {
                let vmin = xtu.voltage_offset_min_mv.unwrap_or(-200) as f32;
                let vmax = xtu.voltage_offset_max_mv.unwrap_or(0) as f32;
                let cur_mv = self.cpu_voltage.round() as i32;
                ui.label(
                    egui::RichText::new(format!("电压偏移  {cur_mv:+} mV"))
                        .size(12.5)
                        .strong()
                        .color(TEXT),
                );
                if ui
                    .add(
                        egui::Slider::new(&mut self.cpu_voltage, vmin..=vmax)
                            .step_by(5.0)
                            .suffix(" mV"),
                    )
                    .changed()
                {
                    self.cpu_dirty = true;
                }
                ui.horizontal_wrapped(|ui| {
                    ui.label(egui::RichText::new("预设").size(12.0).color(MUTED));
                    for v in [0i32, -50, -80, -100, -150, -200] {
                        let label = format!("{v} mV");
                        if chip(ui, &label, cur_mv == v).clicked() {
                            self.cpu_voltage = v as f32;
                            self.cpu_dirty = true;
                        }
                    }
                });
                ui.label(
                    egui::RichText::new(
                        "-80 mV 为常用稳定降压参考；-150/-200 mV 属极限设置，过度降压可能蓝屏/死机，重启即可恢复",
                    )
                    .size(11.5)
                    .color(MUTED),
                );
                ui.add_space(4.0);
                ui.horizontal_wrapped(|ui| {
                    if primary_button(ui, "应用电压偏移").clicked() && !pending {
                        let _ = tx.send(Command::CpuVoltage(self.cpu_voltage.round() as i32));
                        self.cpu_dirty = false;
                    }
                    if ghost_button(ui, "归零").clicked() && !pending {
                        let _ = tx.send(Command::CpuVoltageReset);
                        self.cpu_dirty = false;
                    }
                });
            } else {
                egui::Frame::group(ui.style())
                    .fill(egui::Color32::from_rgb(50, 30, 30))
                    .stroke(egui::Stroke::new(1.0_f32, WARN))
                    .corner_radius(10)
                    .inner_margin(egui::Margin::same(12))
                    .show(ui, |ui| {
                        ui.set_width(ui.available_width());
                        ui.label(
                            egui::RichText::new(
                                "电压偏移不可用：当前 BIOS/固件未开放 MSR 0x150 OC Mailbox（写入探测读回 0 mV）。请在 BIOS 的 Advanced 页把 CFG Lock 和 Overclocking Lock 都设为 Disabled，保存（F10）并重启后再试；两项都关闭后仍不可写则说明该 BIOS/微码已在固件层锁死降压。",
                            )
                            .size(12.0)
                            .color(egui::Color32::from_rgb(244, 200, 200)),
                        );
                        let rb = match xtu.voltage_offset_mv {
                            Some(mv) => format!("{mv:+} mV"),
                            None => "无法读取".to_string(),
                        };
                        ui.label(
                            egui::RichText::new(format!("当前读回：{rb}"))
                                .size(12.0)
                                .strong()
                                .color(WARN),
                        );
                        ui.add_space(4.0);
                        ui.add_enabled_ui(false, |ui| {
                            ui.label(
                                egui::RichText::new(format!(
                                    "电压偏移  {:+} mV",
                                    self.cpu_voltage.round() as i32
                                ))
                                .size(12.5)
                                .strong()
                                .color(MUTED),
                            );
                            ui.add(
                                egui::Slider::new(&mut self.cpu_voltage, -200.0..=0.0)
                                    .step_by(5.0)
                                    .suffix(" mV"),
                            );
                            ui.horizontal_wrapped(|ui| {
                                let _ = primary_button(ui, "应用电压偏移");
                                let _ = ghost_button(ui, "归零");
                            });
                        });
                    });
            }
        });
        ui.add_space(10.0);

        card(ui, |ui| {
            card_header(
                ui,
                "Windows 电源模式（叠加层）",
                Some("PowerSetActiveOverlayScheme"),
                ACCENT,
            );
            ui.add_space(6.0);
            if !shared.overlay.supported {
                ui.label(
                    egui::RichText::new("当前 Windows 不支持或无法读取")
                        .size(12.5)
                        .color(MUTED),
                );
                ui.add_space(4.0);
            }
            ui.columns(3, |cols| {
                for (i, (mode, name, desc)) in OVERLAY_OPTIONS.iter().copied().enumerate() {
                    let active = shared.overlay.active == Some(mode);
                    let id = cols[i].make_persistent_id(("win_overlay", i));
                    let (clicked, _) = click_card(&mut cols[i], id, active, |ui| {
                        ui.horizontal(|ui| {
                            dot(ui, if active { ACCENT } else { MUTED }, 8.0);
                            ui.label(
                                egui::RichText::new(name)
                                    .size(14.0)
                                    .strong()
                                    .color(if active { egui::Color32::WHITE } else { TEXT }),
                            );
                            ui.with_layout(
                                egui::Layout::right_to_left(egui::Align::Center),
                                |ui| {
                                    if active {
                                        ui.label(
                                            egui::RichText::new("当前")
                                                .size(11.0)
                                                .strong()
                                                .color(ACCENT),
                                        );
                                    }
                                },
                            );
                        });
                        ui.add_space(2.0);
                        ui.label(egui::RichText::new(desc).size(11.5).color(MUTED));
                    });
                    if clicked && !pending && shared.overlay.supported {
                        let _ = tx.send(Command::Overlay(mode));
                    }
                }
            });
            ui.add_space(4.0);
            ui.label(
                egui::RichText::new("仅对当前电源状态生效，可随时切换")
                    .size(11.5)
                    .color(MUTED),
            );
        });
        ui.add_space(10.0);

        card(ui, |ui| {
            let schemes_right = format!("已注册 {} 项", shared.power_schemes.len());
            card_header(
                ui,
                "Windows 电源计划",
                Some(schemes_right.as_str()),
                ACCENT,
            );
            ui.add_space(6.0);
            let active_id = active_scheme_id(&shared.power_schemes);
            ui.label(egui::RichText::new("已注册计划").size(12.0).color(MUTED));
            if shared.power_schemes.is_empty() {
                ui.label(
                    egui::RichText::new("未枚举到电源计划")
                        .size(12.5)
                        .color(MUTED),
                );
            } else {
                ui.horizontal_wrapped(|ui| {
                    for p in &shared.power_schemes {
                        let label = if p.active {
                            format!("{} · 当前", p.name)
                        } else {
                            p.name.clone()
                        };
                        if chip(ui, &label, p.active).clicked() && !pending {
                            let _ = tx.send(Command::PowerScheme(p.id.clone()));
                        }
                    }
                });
            }
            ui.add_space(6.0);
            ui.horizontal_wrapped(|ui| {
                ui.label(egui::RichText::new("标准计划").size(12.0).color(MUTED));
                for (guid, name) in STANDARD_SCHEMES {
                    let active = active_id.as_deref() == Some(guid);
                    if chip(ui, name, active).clicked() && !pending {
                        let _ = tx.send(Command::PowerScheme(guid.to_string()));
                    }
                }
            });
            ui.add_space(4.0);
            ui.label(
                egui::RichText::new("Windows 11 笔记本通常只显示“平衡”，标准计划可直接切换。")
                    .size(11.5)
                    .color(MUTED),
            );
        });
        ui.add_space(10.0);

        let power_txt = oc
            .gpu_power_limit_w
            .or(oc.gpu_default_power_limit_w)
            .map(|w| format!("{w} W"))
            .unwrap_or_else(|| "—".into());
        let gpu_sw_txt = match shared.clevo_extras.gpu_switch_supported {
            Some(true) => "固件声明支持（仅只读）",
            Some(false) => "不支持（bit20=0，仅只读）",
            None => "—",
        };
        let xmp_txt = match shared.clevo_extras.xmp_supported {
            Some(true) => "固件声明支持（仅只读）",
            Some(false) => "不支持（bit24=0，仅只读）",
            None => "—",
        };
        let cpu_ratio_txt = if shared.xtu.supports_ratio {
            "可用（MSR 0x1AD，仅本次运行）"
        } else {
            "不可用（需 BIOS 解锁 CPU 超频）"
        };
        let cap_lines = [
            format!("CPU 倍频上限：{cpu_ratio_txt}；功耗墙与电压偏移见上方 CPU 调校卡片"),
            format!("GPU 锁频与功耗墙上调：驱动不支持（功耗上限 = {power_txt}）"),
            format!("GPU 切换（MSHybrid / 独显）：{gpu_sw_txt}"),
            format!("内存 XMP：{xmp_txt}"),
        ];
        card(ui, |ui| {
            card_header(ui, "硬件调校能力说明", Some("只读"), MUTED);
            ui.add_space(4.0);
            for line in &cap_lines {
                ui.label(
                    egui::RichText::new(format!("· {line}"))
                        .size(12.0)
                        .color(MUTED),
                );
            }
        });
        ui.add_space(10.0);
    }

    fn page_power(
        &mut self,
        ui: &mut egui::Ui,
        s: &EcSnapshot,
        pending: bool,
        tx: &Sender<Command>,
        shared: &Shared,
    ) {
        card(ui, |ui| {
            card_header(ui, "供电与实时功耗", None, ACCENT);
            ui.add_space(8.0);
            let w3 = kpi_width(ui, 3);
            ui.horizontal_wrapped(|ui| {
                let (src, src_col, src_sub) = match (s.ac_online, s.battery_charging) {
                    (Some(true), Some(true)) => ("AC · 充电中", GOOD, "外接适配器已连接"),
                    (Some(true), _) => ("AC 电源", GOOD, "外接适配器已连接"),
                    (Some(false), _) => ("电池供电", WARN, "正在使用电池"),
                    _ => ("—", MUTED, "电源状态未知"),
                };
                kpi_tile(ui, w3, "电源来源", src, src_sub, src_col);
                kpi_tile(
                    ui,
                    w3,
                    "CPU 实时功率",
                    &fmt_f(s.cpu_power_w, 1, " W"),
                    &format!("利用率 {}", fmt_u(s.cpu_util_pct.map(|v| v as u32), "%")),
                    ACCENT,
                );
                kpi_tile(
                    ui,
                    w3,
                    "GPU 实时功率",
                    &fmt_f(s.gpu_power_w, 1, " W"),
                    &format!("占用率 {}", fmt_u(s.gpu_util_pct, "%")),
                    PURPLE,
                );
            });
        });
        ui.add_space(10.0);

        card(ui, |ui| {
            card_header(ui, "电池充电阈值（FlexiCharger）", Some("写入 EC · 重启后保留"), GOOD);
            ui.add_space(6.0);
            match (
                s.charge_limit_start,
                s.charge_limit_stop,
                s.charge_limit_enabled,
            ) {
                (Some(start), Some(stop), Some(enabled)) => {
                    ui.horizontal_wrapped(|ui| {
                        ui.label(
                            egui::RichText::new(format!(
                                "当前：{}起充 {start}% / 停充 {stop}%",
                                if enabled {
                                    "限制充电 · "
                                } else {
                                    "充满 100%（不限制）· "
                                }
                            ))
                            .size(13.0)
                            .strong()
                            .color(TEXT),
                        );
                        let (pill, col, bg) = if enabled {
                            ("已启用", GOOD, egui::Color32::from_rgb(20, 48, 40))
                        } else {
                            ("未限制", MUTED, CARD_SOFT)
                        };
                        egui::Frame::NONE
                            .fill(bg)
                            .stroke(egui::Stroke::new(1.0_f32, col))
                            .corner_radius(6)
                            .inner_margin(egui::Margin::symmetric(8, 2))
                            .show(ui, |ui| {
                                ui.label(
                                    egui::RichText::new(pill).size(11.0).strong().color(col),
                                );
                            });
                    });
                }
                _ => {
                    ui.label(
                        egui::RichText::new("读取中 / 不支持（需管理员权限与 CLEVO_GET）")
                            .size(12.5)
                            .color(MUTED),
                    );
                }
            }
            ui.add_space(8.0);
            let valid = self.charge_start < self.charge_stop;
            let limit_active = s.charge_limit_enabled == Some(true);
            let full_active = s.charge_limit_enabled == Some(false);
            ui.columns(2, |cols| {
                let full_id = cols[0].make_persistent_id("charge_mode_full");
                let (full_clicked, _) = click_card(&mut cols[0], full_id, full_active, |ui| {
                    ui.horizontal(|ui| {
                        dot(ui, if full_active { GOOD } else { MUTED }, 8.0);
                        ui.label(
                            egui::RichText::new("充满 100%（不限制）")
                                .size(14.0)
                                .strong()
                                .color(if full_active {
                                    egui::Color32::WHITE
                                } else {
                                    TEXT
                                }),
                        );
                        ui.with_layout(
                            egui::Layout::right_to_left(egui::Align::Center),
                            |ui| {
                                if full_active {
                                    ui.label(
                                        egui::RichText::new("当前")
                                            .size(11.0)
                                            .strong()
                                            .color(GOOD),
                                    );
                                }
                            },
                        );
                    });
                    ui.add_space(3.0);
                    ui.label(
                        egui::RichText::new("关闭阈值限制，电池充电至 100%")
                            .size(11.5)
                            .color(MUTED),
                    );
                });
                if full_clicked && !pending {
                    let _ = tx.send(Command::ChargeLimit {
                        enabled: false,
                        start: self.charge_start,
                        stop: self.charge_stop,
                    });
                    self.charge_dirty = false;
                }
                let limit_id = cols[1].make_persistent_id("charge_mode_limit");
                let (limit_clicked, _) = click_card(&mut cols[1], limit_id, limit_active, |ui| {
                    ui.horizontal(|ui| {
                        dot(ui, if limit_active { ACCENT } else { MUTED }, 8.0);
                        ui.label(
                            egui::RichText::new("启用阈值限制")
                                .size(14.0)
                                .strong()
                                .color(if limit_active {
                                    egui::Color32::WHITE
                                } else {
                                    TEXT
                                }),
                        );
                        ui.with_layout(
                            egui::Layout::right_to_left(egui::Align::Center),
                            |ui| {
                                if limit_active {
                                    ui.label(
                                        egui::RichText::new("当前")
                                            .size(11.0)
                                            .strong()
                                            .color(ACCENT),
                                    );
                                }
                            },
                        );
                    });
                    ui.add_space(3.0);
                    ui.label(
                        egui::RichText::new("低于起充开始充电，达到停充停止充电")
                            .size(11.5)
                            .color(MUTED),
                    );
                });
                if limit_clicked && !pending && valid {
                    let _ = tx.send(Command::ChargeLimit {
                        enabled: true,
                        start: self.charge_start,
                        stop: self.charge_stop,
                    });
                    self.charge_dirty = false;
                }
            });
            ui.add_space(8.0);
            ui.horizontal_wrapped(|ui| {
                ui.label(egui::RichText::new("起充阈值").size(12.0).color(MUTED));
                for v in [40u8, 50, 60, 70, 80, 95] {
                    if chip(ui, &format!("{v}%"), self.charge_start == v).clicked() {
                        self.charge_start = v;
                        self.charge_dirty = true;
                    }
                }
            });
            ui.add_space(4.0);
            ui.horizontal_wrapped(|ui| {
                ui.label(egui::RichText::new("停充阈值").size(12.0).color(MUTED));
                for v in [60u8, 70, 80, 90, 100] {
                    if chip(ui, &format!("{v}%"), self.charge_stop == v).clicked() {
                        self.charge_stop = v;
                        self.charge_dirty = true;
                    }
                }
            });
            if !valid {
                ui.add_space(4.0);
                ui.label(
                    egui::RichText::new("起充必须小于停充")
                        .size(12.0)
                        .strong()
                        .color(WARN),
                );
            }
            ui.add_space(8.0);
            ui.horizontal_wrapped(|ui| {
                let apply_ready = valid && !pending;
                let apply = ui.add_enabled(
                    apply_ready,
                    egui::Button::new(
                        egui::RichText::new("应用充电阈值")
                            .size(13.0)
                            .strong()
                            .color(if apply_ready { INK } else { MUTED }),
                    )
                    .fill(if apply_ready { ACCENT } else { CARD_SOFT })
                    .stroke(egui::Stroke::new(
                        1.0_f32,
                        if apply_ready { ACCENT } else { STROKE },
                    ))
                    .corner_radius(8)
                    .min_size(egui::vec2(0.0, 32.0)),
                );
                if apply.clicked() && apply_ready {
                    let _ = tx.send(Command::ChargeLimit {
                        enabled: true,
                        start: self.charge_start,
                        stop: self.charge_stop,
                    });
                    self.charge_dirty = false;
                }
                let restore = ui.add_enabled(
                    !pending,
                    egui::Button::new(
                        egui::RichText::new("恢复充满模式")
                            .size(13.0)
                            .color(if pending { MUTED } else { TEXT }),
                    )
                    .corner_radius(8)
                    .min_size(egui::vec2(0.0, 32.0)),
                );
                if restore.clicked() && !pending {
                    let _ = tx.send(Command::ChargeLimit {
                        enabled: false,
                        start: self.charge_start,
                        stop: self.charge_stop,
                    });
                    self.charge_dirty = false;
                }
                if pending {
                    ui.label(egui::RichText::new("正在写入 EC…").size(11.5).color(MUTED));
                }
            });
            ui.add_space(6.0);
            ui.label(
                egui::RichText::new("阈值由 EC/BIOS 保存并在重启后保留；原厂允许起充 40/50/60/70/80/95%，停充 60/70/80/90/100%，起充必须小于停充。启用后低于起充开始充电，达到停充停止充电。")
                    .size(11.5)
                    .color(MUTED),
            );
        });
        ui.add_space(10.0);

        ui.horizontal(|ui| {
            dot(ui, ACCENT, 8.0);
            ui.label(egui::RichText::new("电源模式").size(15.0).strong().color(TEXT));
            ui.label(
                egui::RichText::new("点击卡片立即切换，写入 EC 后由 PawnIO 持久化")
                    .size(11.0)
                    .color(MUTED),
            );
        });
        ui.add_space(6.0);
        let modes = [
            (
                EcPowerMode::Quiet,
                "安静",
                "降低风扇噪音与功耗上限，适合夜间与轻办公。",
            ),
            (
                EcPowerMode::PowerSaving,
                "省电",
                "优先延长电池续航，限制 CPU 与显卡性能释放。",
            ),
            (
                EcPowerMode::Entertainment,
                "娱乐",
                "均衡性能与噪音，适合影音播放与日常使用。",
            ),
            (
                EcPowerMode::Performance,
                "性能",
                "释放全部性能，提高功耗与风扇转速上限。",
            ),
        ];
        for pair in modes.chunks(2) {
            ui.columns(2, |cols| {
                for (i, (mode, name, desc)) in pair.iter().enumerate() {
                    let active = s.power_mode == Some(*mode);
                    let id = cols[i].make_persistent_id(("power_mode", mode.code()));
                    let (clicked, _) = click_card(&mut cols[i], id, active, |ui| {
                        ui.horizontal(|ui| {
                            dot(ui, if active { ACCENT } else { MUTED }, 8.0);
                            ui.label(
                                egui::RichText::new(*name)
                                    .size(16.0)
                                    .strong()
                                    .color(if active {
                                        egui::Color32::WHITE
                                    } else {
                                        TEXT
                                    }),
                            );
                            ui.with_layout(
                                egui::Layout::right_to_left(egui::Align::Center),
                                |ui| {
                                    if active {
                                        ui.label(
                                            egui::RichText::new("当前")
                                                .size(11.0)
                                                .strong()
                                                .color(ACCENT),
                                        );
                                    }
                                },
                            );
                        });
                        ui.add_space(4.0);
                        ui.label(egui::RichText::new(*desc).size(12.0).color(MUTED));
                    });
                    if clicked && !pending {
                        let _ = tx.send(Command::Power(*mode));
                    }
                }
            });
            ui.add_space(8.0);
        }
        ui.add_space(2.0);

        card(ui, |ui| {
            card_header(ui, "Windows 电源模式与计划", Some("快捷切换"), ACCENT);
            ui.add_space(4.0);
            ui.horizontal_wrapped(|ui| {
                ui.label(egui::RichText::new("电源模式").size(12.0).color(MUTED));
                for (mode, name, _) in OVERLAY_OPTIONS.iter().copied() {
                    let active = shared.overlay.active == Some(mode);
                    if chip(ui, name, active).clicked() && !pending && shared.overlay.supported {
                        let _ = tx.send(Command::Overlay(mode));
                    }
                }
                if !shared.overlay.supported {
                    ui.label(
                        egui::RichText::new("当前 Windows 不支持或无法读取")
                            .size(11.0)
                            .color(MUTED),
                    );
                }
            });
            ui.add_space(4.0);
            ui.horizontal_wrapped(|ui| {
                ui.label(egui::RichText::new("电源计划").size(12.0).color(MUTED));
                let active_id = active_scheme_id(&shared.power_schemes);
                for (guid, name) in STANDARD_SCHEMES {
                    let active = active_id.as_deref() == Some(guid);
                    if chip(ui, name, active).clicked() && !pending {
                        let _ = tx.send(Command::PowerScheme(guid.to_string()));
                    }
                }
                if let Some(act) = shared.power_schemes.iter().find(|p| p.active) {
                    ui.label(
                        egui::RichText::new(format!("当前：{}", act.name))
                            .size(11.5)
                            .strong()
                            .color(GOOD),
                    );
                }
            });
            ui.label(
                egui::RichText::new("更多电源计划与详细说明见“性能调优”页")
                    .size(11.0)
                    .color(MUTED),
            );
        });
        ui.add_space(10.0);

        card(ui, |ui| {
            card_header(ui, "系统电源操作", Some("立即生效"), WARN);
            ui.add_space(6.0);
            ui.horizontal_wrapped(|ui| {
                let sleep = ui
                    .add(
                        egui::Button::new(
                            egui::RichText::new("睡眠 (S3)").size(13.0).strong().color(WARN),
                        )
                        .fill(egui::Color32::from_rgb(48, 36, 22))
                        .stroke(egui::Stroke::new(1.0_f32, WARN))
                        .corner_radius(8)
                        .min_size(egui::vec2(0.0, 32.0)),
                    )
                    .on_hover_text("立即进入睡眠（S3 支持，休眠未启用）");
                if sleep.clicked() && !pending {
                    let _ = tx.send(Command::Sleep);
                }
                let lock = ui
                    .add(
                        egui::Button::new(
                            egui::RichText::new("锁定工作站").size(13.0).strong().color(DANGER),
                        )
                        .fill(egui::Color32::from_rgb(48, 26, 32))
                        .stroke(egui::Stroke::new(1.0_f32, DANGER))
                        .corner_radius(8)
                        .min_size(egui::vec2(0.0, 32.0)),
                    )
                    .on_hover_text("锁定当前 Windows 会话");
                if lock.clicked() && !pending {
                    let _ = tx.send(Command::Lock);
                }
                ui.label(
                    egui::RichText::new("睡眠/锁屏会立即生效")
                        .size(11.5)
                        .color(MUTED),
                );
            });
        });
        ui.add_space(10.0);

        card(ui, |ui| {
            let health = battery_health(s);
            let hdr = match health {
                Some(h) => format!("健康度 {h:.1}%"),
                None => "健康度 —".to_string(),
            };
            let hcol = match health {
                Some(h) if h >= 80.0 => GOOD,
                Some(h) if h >= 60.0 => WARN,
                Some(_) => DANGER,
                None => MUTED,
            };
            card_header(ui, "电池健康", Some(hdr.as_str()), GOOD);
            ui.add_space(6.0);
            progress(ui, health.unwrap_or(0.0) / 100.0, hcol, 8.0);
            ui.add_space(8.0);
            ui.columns(2, |cols| {
                let c = &mut cols[0];
                kv_row(c, "设计容量 (mAh)", &fmt_u(s.battery_design_mah, " mAh"), TEXT);
                kv_row(c, "满充容量 (mWh)", &fmt_u(s.battery_full_mwh, " mWh"), TEXT);
                kv_row(c, "设计容量 (mWh)", &fmt_u(s.battery_design_mwh, " mWh"), TEXT);
                let h = match health {
                    Some(h) => format!("{h:.1}%"),
                    None => "—".into(),
                };
                kv_row(c, "健康度", &h, hcol);
                let cyc = match s.battery_cycle_count {
                    Some(n) if n > 0 => format!("{n} 次"),
                    _ => "未上报".into(),
                };
                kv_row(c, "循环次数", &cyc, TEXT);

                let c = &mut cols[1];
                kv_row(c, "剩余容量", &fmt_u(s.battery_remaining_mwh, " mWh"), TEXT);
                let volt = match s.battery_voltage_mv {
                    Some(mv) => format!("{:.2} V", mv as f32 / 1000.0),
                    None => "—".into(),
                };
                kv_row(c, "电压", &volt, TEXT);
                if let Some(w) = s.battery_charge_rate_mw.filter(|v| *v > 0) {
                    kv_row(c, "充电功率", &format!("{:.1} W", w as f32 / 1000.0), GOOD);
                }
                if let Some(w) = s.battery_discharge_rate_mw.filter(|v| *v > 0) {
                    kv_row(c, "放电功率", &format!("{:.1} W", w as f32 / 1000.0), WARN);
                }
                kv_row(c, "电池型号", opt_text(s.battery_model.as_deref()), TEXT);
                kv_row(c, "电池化学", opt_text(s.battery_chemistry.as_deref()), TEXT);
            });
        });
        ui.add_space(10.0);
    }

    fn page_cooling(
        &mut self,
        ui: &mut egui::Ui,
        s: &EcSnapshot,
        pending: bool,
        tx: &Sender<Command>,
    ) {
        let w4 = kpi_width(ui, 4);
        ui.horizontal_wrapped(|ui| {
            kpi_tile(
                ui,
                w4,
                "CPU 温度",
                &fmt_temp(s.cpu_temp_c),
                "EC 0x07",
                temp_color(s.cpu_temp_c),
            );
            let gt = match s.gpu_temp_c {
                Some(t) => format!("{t} °C"),
                None => "—".into(),
            };
            kpi_tile(
                ui,
                w4,
                "GPU 温度",
                &gt,
                "NVML 实时",
                gpu_temp_color(s.gpu_temp_c),
            );
            let cf = fmt_u(s.cpu_fan_rpm, " RPM");
            let cfs = format!(
                "占空比 {}",
                fmt_u(s.cpu_fan_duty.map(|d| d as u32), "%")
            );
            kpi_tile(ui, w4, "CPU 风扇", &cf, &cfs, fan_color(s.cpu_fan_rpm));
            let gf = fmt_u(s.gpu_fan_rpm, " RPM");
            let gfs = format!(
                "占空比 {}",
                fmt_u(s.gpu_fan_duty.map(|d| d as u32), "%")
            );
            kpi_tile(ui, w4, "GPU 风扇", &gf, &gfs, fan_color(s.gpu_fan_rpm));
        });
        ui.add_space(10.0);

        card(ui, |ui| {
            let cur_off = format!(
                "当前偏移 {}",
                fmt_u(s.fan_offset_percent.map(|v| v as u32), "%")
            );
            card_header(ui, "风扇模式", Some(cur_off.as_str()), ACCENT);
            ui.add_space(6.0);
            ui.horizontal_wrapped(|ui| {
                for (mode, name) in [
                    (EcFanMode::Auto, "自动"),
                    (EcFanMode::Max, "最大"),
                    (EcFanMode::Silent, "静音"),
                    (EcFanMode::MaxQ, "MAX-Q"),
                ] {
                    let active = s.fan_mode == Some(mode);
                    if chip(ui, name, active).clicked() && !pending {
                        let _ = tx.send(Command::Fan(mode));
                    }
                }
                if s.fan_mode == Some(EcFanMode::Custom) {
                    egui::Frame::group(ui.style())
                        .fill(egui::Color32::from_rgb(19, 44, 36))
                        .stroke(egui::Stroke::new(1.0_f32, GOOD))
                        .corner_radius(14)
                        .inner_margin(egui::Margin::same(6))
                        .show(ui, |ui| {
                            ui.label(
                                egui::RichText::new("自定义曲线运行中")
                                    .size(11.0)
                                    .strong()
                                    .color(GOOD),
                            );
                        });
                }
            });
            if s.fan_mode == Some(EcFanMode::Custom) {
                ui.label(
                    egui::RichText::new("当前由自定义温控曲线接管；选择上方任一预设即可退出自定义模式。")
                        .size(11.0)
                        .color(MUTED),
                );
            }
            ui.add_space(8.0);
            ui.separator();
            ui.add_space(6.0);
            ui.label(egui::RichText::new("风扇偏移").size(12.0).color(MUTED));
            ui.spacing_mut().slider_width = (ui.available_width() - 72.0).max(140.0);
            ui.add(
                egui::Slider::new(&mut self.fan_offset, 0.0..=100.0)
                    .step_by(5.0)
                    .suffix("%"),
            );
            ui.add_space(4.0);
            ui.horizontal_wrapped(|ui| {
                if primary_button(ui, "应用偏移").clicked() && !pending {
                    let _ = tx.send(Command::FanOffset(self.fan_offset.round() as u8));
                }
                if ghost_button(ui, "重置为 0").clicked() && !pending {
                    self.fan_offset = 0.0;
                    let _ = tx.send(Command::FanOffset(0));
                }
                ui.label(
                    egui::RichText::new(format!(
                        "当前 {} · 偏移叠加在自动曲线上，0 表示不偏移",
                        fmt_u(s.fan_offset_percent.map(|v| v as u32), "%")
                    ))
                    .size(11.0)
                    .color(MUTED),
                );
            });
        });
        ui.add_space(10.0);

        let fan_cpu = &mut self.fan_cpu;
        let fan_gpu = &mut self.fan_gpu;
        let fan_defaults = self.fan_defaults;
        card(ui, |ui| {
            card_header(ui, "自定义风扇曲线", Some("4 点温控 · 端点固定"), WARN);
            ui.add_space(8.0);
            ui.columns(2, |cols| {
                curve_column(&mut cols[0], "CPU 风扇", ACCENT, fan_cpu);
                curve_column(&mut cols[1], "GPU 风扇", PURPLE, fan_gpu);
            });
            ui.add_space(8.0);
            ui.horizontal_wrapped(|ui| {
                if primary_button(ui, "应用自定义曲线").clicked() && !pending {
                    let _ = tx.send(Command::FanCurve {
                        cpu: FanCurve { points: *fan_cpu },
                        gpu: FanCurve { points: *fan_gpu },
                    });
                }
                if ghost_button(ui, "恢复默认").clicked() && !pending {
                    if let Some((cpu, gpu)) = fan_defaults {
                        *fan_cpu = cpu;
                        *fan_gpu = gpu;
                    } else if let Some(table) = s.fan_table {
                        *fan_cpu = table.cpu.points;
                        *fan_gpu = table.gpu.points;
                    }
                }
                ui.label(
                    egui::RichText::new("应用后 EC 立即以自定义曲线接管两把风扇")
                        .size(11.0)
                        .color(MUTED),
                );
            });
        });
        ui.add_space(10.0);
    }

    fn page_keyboard(
        &mut self,
        ui: &mut egui::Ui,
        s: &EcSnapshot,
        pending: bool,
        tx: &Sender<Command>,
    ) {
        card(ui, |ui| {
            let mode_txt = match s.kb_mode {
                Some(m) => format!("当前灯效：{}", kb_mode_name(m)),
                None => "当前灯效：—".to_string(),
            };
            card_header(ui, "键盘背光 · 三分区 RGB", Some(mode_txt.as_str()), PURPLE);
            ui.add_space(6.0);
            let (rect, _) =
                ui.allocate_exact_size(egui::vec2(ui.available_width(), 72.0), egui::Sense::hover());
            let p = ui.painter().clone();
            p.rect_filled(rect, egui::CornerRadius::same(10), PANEL_DEEP);
            let zg = 6.0;
            let zw = ((rect.width() - 24.0 - zg * 2.0) / 3.0).max(20.0);
            for (i, (zn, zc)) in [
                ("左区", self.kb_left),
                ("中区", self.kb_mid),
                ("右区", self.kb_right),
            ]
            .into_iter()
            .enumerate()
            {
                let x = rect.left() + 12.0 + (zw + zg) * i as f32;
                let zr = egui::Rect::from_min_size(
                    egui::pos2(x, rect.top() + 10.0),
                    egui::vec2(zw, rect.height() - 20.0),
                );
                p.rect_filled(zr, egui::CornerRadius::same(8), rgb(zc));
                p.text(
                    zr.center(),
                    egui::Align2::CENTER_CENTER,
                    format!("{zn}  {}", hex_str(zc)),
                    egui::FontId::proportional(12.0),
                    text_on(zc),
                );
            }
            ui.add_space(8.0);
            ui.label(egui::RichText::new("亮度档位").size(12.0).color(MUTED));
            ui.horizontal_wrapped(|ui| {
                for (level, name) in [
                    (0u8, "关闭"),
                    (1, "25%"),
                    (2, "50%"),
                    (3, "75%"),
                    (4, "100%"),
                ] {
                    let active = s.kb_level == Some(level);
                    if chip(ui, name, active).clicked() && !pending {
                        let _ = tx.send(Command::KbApply {
                            level,
                            mode: s.kb_mode.unwrap_or(1),
                            left: self.kb_left,
                            mid: self.kb_mid,
                            right: self.kb_right,
                        });
                    }
                }
            });
        });
        ui.add_space(10.0);

        card(ui, |ui| {
            card_header(ui, "分区颜色", Some("修改后点击“应用当前颜色”写入"), ACCENT);
            ui.add_space(6.0);
            let mut dirty_set = false;
            ui.columns(3, |cols| {
                let zones: [(&str, &mut [u8; 3]); 3] = [
                    ("左区", &mut self.kb_left),
                    ("中区", &mut self.kb_mid),
                    ("右区", &mut self.kb_right),
                ];
                for (i, (zn, zc)) in zones.into_iter().enumerate() {
                    let c = &mut cols[i];
                    c.label(egui::RichText::new(zn).size(12.0).color(MUTED));
                    c.horizontal(|ui| {
                        let changed = ui.color_edit_button_srgb(zc).changed();
                        ui.label(
                            egui::RichText::new(hex_str(*zc))
                                .size(12.0)
                                .monospace()
                                .color(TEXT),
                        );
                        if changed {
                            dirty_set = true;
                        }
                    });
                }
            });
            if dirty_set {
                self.kb_dirty = true;
            }
            ui.add_space(8.0);
            ui.label(
                egui::RichText::new("快捷色（三区同色，立即应用静态模式）")
                    .size(12.0)
                    .color(MUTED),
            );
            ui.horizontal_wrapped(|ui| {
                for (name, color) in [
                    ("红", [255u8, 0, 0]),
                    ("橙", [255, 128, 0]),
                    ("黄", [255, 220, 0]),
                    ("绿", [0, 255, 0]),
                    ("青", [0, 255, 255]),
                    ("蓝", [0, 0, 255]),
                    ("紫", [160, 0, 255]),
                    ("白", [255, 255, 255]),
                ] {
                    let fg = text_on(color);
                    let resp = ui.add(
                        egui::Button::new(
                            egui::RichText::new(name).size(13.0).strong().color(fg),
                        )
                        .fill(rgb(color))
                        .stroke(egui::Stroke::new(1.0_f32, STROKE))
                        .corner_radius(8)
                        .min_size(egui::vec2(42.0, 30.0)),
                    );
                    if resp.clicked() && !pending {
                        self.kb_left = color;
                        self.kb_mid = color;
                        self.kb_right = color;
                        self.kb_dirty = true;
                        let _ = tx.send(Command::KbApply {
                            level: s.kb_level.unwrap_or(4),
                            mode: 1,
                            left: color,
                            mid: color,
                            right: color,
                        });
                    }
                }
            });
            ui.add_space(8.0);
            if primary_button(ui, "应用当前颜色").clicked() && !pending {
                let _ = tx.send(Command::KbApply {
                    level: s.kb_level.unwrap_or(4),
                    mode: s.kb_mode.unwrap_or(1),
                    left: self.kb_left,
                    mid: self.kb_mid,
                    right: self.kb_right,
                });
            }
        });
        ui.add_space(10.0);

        card(ui, |ui| {
            card_header(ui, "灯效模式", Some("点击立即生效"), PURPLE);
            ui.add_space(6.0);
            ui.horizontal_wrapped(|ui| {
                for (mode, name) in [
                    (1u8, "静态分区"),
                    (0, "随机"),
                    (2, "呼吸"),
                    (3, "循环"),
                    (4, "波浪"),
                    (5, "律动"),
                    (6, "节奏"),
                    (7, "闪烁"),
                ] {
                    let active = s.kb_mode == Some(mode);
                    if chip(ui, name, active).clicked() && !pending {
                        let _ = tx.send(Command::KbApply {
                            level: s.kb_level.unwrap_or(4),
                            mode,
                            left: self.kb_left,
                            mid: self.kb_mid,
                            right: self.kb_right,
                        });
                    }
                }
            });
        });
        ui.add_space(10.0);

        card(ui, |ui| {
            card_header(ui, "背光休眠", Some("无操作后自动关闭键盘背光"), ACCENT);
            ui.add_space(6.0);
            ui.horizontal_wrapped(|ui| {
                for (secs, name) in [
                    (0u32, "关闭"),
                    (15, "15 秒"),
                    (30, "30 秒"),
                    (60, "1 分钟"),
                    (120, "2 分钟"),
                    (300, "5 分钟"),
                    (600, "10 分钟"),
                    (1800, "30 分钟"),
                ] {
                    let active = s.kb_sleep_secs == Some(secs);
                    if chip(ui, name, active).clicked() && !pending {
                        let _ = tx.send(Command::KbSleep(secs));
                    }
                }
            });
        });
        ui.add_space(10.0);
    }

    fn page_display(
        &mut self,
        ui: &mut egui::Ui,
        s: &EcSnapshot,
        pending: bool,
        tx: &Sender<Command>,
        shared: &Shared,
    ) {
        let cur_pct = s
            .brightness_pct
            .unwrap_or(self.brightness.round().clamp(0.0, 100.0) as u8);
        card(ui, |ui| {
            card_header(ui, "屏幕亮度", Some("WMI 背光控制"), ACCENT);
            ui.add_space(6.0);
            ui.horizontal(|ui| {
                ui.label(
                    egui::RichText::new(format!("{cur_pct}%"))
                        .size(34.0)
                        .strong()
                        .color(ACCENT),
                );
                ui.vertical(|ui| {
                    ui.label(egui::RichText::new("当前亮度").size(12.0).color(MUTED));
                    ui.label(
                        egui::RichText::new(match s.brightness_pct {
                            Some(_) => "实时读取自 WMI",
                            None => "未读取到亮度（WMI 不可用）",
                        })
                        .size(12.0)
                        .color(MUTED),
                    );
                });
            });
            ui.add_space(4.0);
            progress(ui, cur_pct as f32 / 100.0, ACCENT, 8.0);
            ui.add_space(8.0);
            ui.spacing_mut().slider_width = (ui.available_width() - 72.0).max(140.0);
            let resp = ui.add(
                egui::Slider::new(&mut self.brightness, 0.0..=100.0)
                    .step_by(1.0)
                    .suffix("%"),
            );
            if resp.changed() {
                self.brightness_dirty = true;
            }
            ui.add_space(6.0);
            ui.horizontal_wrapped(|ui| {
                if primary_button(ui, "应用亮度").clicked() && !pending {
                    let _ = tx.send(Command::Brightness(
                        self.brightness.round().clamp(0.0, 100.0) as u8,
                    ));
                    self.brightness_dirty = false;
                }
                ui.label(egui::RichText::new("快捷").size(12.0).color(MUTED));
                for v in [25u8, 50, 75, 100] {
                    let active = s.brightness_pct == Some(v);
                    if chip(ui, &format!("{v}%"), active).clicked() && !pending {
                        self.brightness = v as f32;
                        self.brightness_dirty = false;
                        let _ = tx.send(Command::Brightness(v));
                    }
                }
                let off = ui
                    .add(
                        egui::Button::new(
                            egui::RichText::new("关闭屏幕").size(13.0).strong().color(DANGER),
                        )
                        .fill(egui::Color32::from_rgb(48, 26, 32))
                        .stroke(egui::Stroke::new(1.0_f32, DANGER))
                        .corner_radius(8)
                        .min_size(egui::vec2(0.0, 30.0)),
                    )
                    .on_hover_text("立即关闭屏幕背光；按任意键或移动鼠标即可恢复");
                if off.clicked() && !pending {
                    let _ = tx.send(Command::LcdOff);
                }
            });
        });
        ui.add_space(10.0);

        let mut modes: Vec<extra::DisplayMode> = Vec::new();
        let mut seen_modes: Vec<(u32, u32, u32)> = Vec::new();
        for m in &shared.display_modes {
            if m.width == 0 || m.height == 0 || m.refresh_hz == 0 {
                continue;
            }
            let key = (m.width, m.height, m.refresh_hz);
            if seen_modes.contains(&key) {
                continue;
            }
            seen_modes.push(key);
            modes.push(m.clone());
        }
        modes.sort_by(|a, b| {
            (b.width.saturating_mul(b.height))
                .cmp(&(a.width.saturating_mul(a.height)))
                .then_with(|| b.width.cmp(&a.width))
                .then_with(|| b.height.cmp(&a.height))
                .then_with(|| b.refresh_hz.cmp(&a.refresh_hz))
        });
        let inv_disp = s
            .inventory
            .displays
            .iter()
            .find(|d| d.width > 0 && d.height > 0);
        let cur_mode = modes
            .iter()
            .find(|m| m.current)
            .map(|m| (m.width, m.height, m.refresh_hz))
            .or_else(|| {
                inv_disp.and_then(|d| {
                    modes
                        .iter()
                        .find(|m| {
                            m.width == d.width
                                && m.height == d.height
                                && (d.refresh_hz == 0 || m.refresh_hz == d.refresh_hz)
                        })
                        .map(|m| (m.width, m.height, m.refresh_hz))
                })
            })
            .or_else(|| {
                inv_disp.and_then(|d| {
                    modes
                        .iter()
                        .find(|m| m.width == d.width && m.height == d.height)
                        .map(|m| (m.width, m.height, m.refresh_hz))
                })
            });
        if self.selected_mode.is_none() {
            self.selected_mode = cur_mode;
        }
        card(ui, |ui| {
            card_header(
                ui,
                "显示模式（分辨率 / 刷新率）",
                Some("仅本次会话生效"),
                PURPLE,
            );
            ui.add_space(6.0);
            if modes.is_empty() {
                ui.label(
                    egui::RichText::new("未枚举到显示模式")
                        .size(13.0)
                        .color(MUTED),
                );
            } else {
                let cur_txt = match cur_mode {
                    Some((w, h, hz)) => format!("{w} × {h} @ {hz} Hz"),
                    None => match inv_disp {
                        Some(d) => format!("{} × {} @ {} Hz", d.width, d.height, d.refresh_hz),
                        None => "—".into(),
                    },
                };
                kv_row(ui, "当前模式", &cur_txt, GOOD);
                ui.add_space(4.0);
                let selected_text = match self.selected_mode {
                    Some((w, h, hz)) => format!("{w} × {h} @ {hz} Hz"),
                    None => "选择显示模式".into(),
                };
                ui.horizontal(|ui| {
                    ui.label(egui::RichText::new("目标模式").size(12.5).color(MUTED));
                    egui::ComboBox::from_id_salt("display_mode_combo")
                        .selected_text(selected_text)
                        .width((ui.available_width() - 8.0).max(180.0))
                        .show_ui(ui, |ui| {
                            for m in &modes {
                                let key = (m.width, m.height, m.refresh_hz);
                                let mut label =
                                    format!("{} × {} @ {} Hz", m.width, m.height, m.refresh_hz);
                                if m.current {
                                    label.push_str(" · 当前");
                                }
                                ui.selectable_value(&mut self.selected_mode, Some(key), label);
                            }
                        });
                });
                ui.add_space(4.0);
                ui.horizontal_wrapped(|ui| {
                    if primary_button(ui, "应用显示模式").clicked() && !pending {
                        if let Some((width, height, refresh_hz)) = self.selected_mode {
                            let _ = tx.send(Command::DisplayMode {
                                width,
                                height,
                                refresh_hz,
                            });
                        }
                    }
                    ui.label(
                        egui::RichText::new(format!("共 {} 个可选模式", modes.len()))
                            .size(11.5)
                            .color(MUTED),
                    );
                });
            }
            ui.add_space(4.0);
            ui.label(
                egui::RichText::new("仅本次会话生效，不写入注册表；外接/虚拟显示环境下以实际可选模式为准")
                    .size(11.5)
                    .color(MUTED),
            );
        });
        ui.add_space(10.0);

        ui.horizontal(|ui| {
            dot(ui, ACCENT, 8.0);
            ui.label(egui::RichText::new("设备开关").size(15.0).strong().color(TEXT));
            ui.label(
                egui::RichText::new("点击卡片切换状态")
                    .size(11.0)
                    .color(MUTED),
            );
        });
        ui.add_space(6.0);
        ui.columns(3, |cols| {
            let tp = s.touchpad_on;
            let id = cols[0].make_persistent_id("dev_touchpad");
            let (clicked, _) = click_card(&mut cols[0], id, tp == Some(true), |ui| {
                ui.label(egui::RichText::new("触控板").size(13.0).color(MUTED));
                ui.add_space(2.0);
                ui.horizontal(|ui| {
                    let color = match tp {
                        Some(true) => GOOD,
                        _ => MUTED,
                    };
                    dot(ui, color, 8.0);
                    ui.label(
                        egui::RichText::new(match tp {
                            Some(true) => "开",
                            Some(false) => "关",
                            None => "—",
                        })
                        .size(20.0)
                        .strong()
                        .color(color),
                    );
                });
                ui.label(egui::RichText::new("点击切换").size(11.0).color(MUTED));
            });
            if clicked && !pending {
                let _ = tx.send(Command::Touchpad(!tp.unwrap_or(false)));
            }

            let cam = s.camera_on;
            let id = cols[1].make_persistent_id("dev_camera");
            let (clicked, _) = click_card(&mut cols[1], id, cam == Some(true), |ui| {
                ui.label(egui::RichText::new("摄像头").size(13.0).color(MUTED));
                ui.add_space(2.0);
                ui.horizontal(|ui| {
                    let color = match cam {
                        Some(true) => GOOD,
                        _ => MUTED,
                    };
                    dot(ui, color, 8.0);
                    ui.label(
                        egui::RichText::new(match cam {
                            Some(true) => "开",
                            Some(false) => "关",
                            None => "—",
                        })
                        .size(20.0)
                        .strong()
                        .color(color),
                    );
                });
                ui.label(egui::RichText::new("点击切换").size(11.0).color(MUTED));
            });
            if clicked && !pending {
                let _ = tx.send(Command::Camera(!cam.unwrap_or(false)));
            }

            let lw = s.left_win_disabled;
            let id = cols[2].make_persistent_id("dev_leftwin");
            let (clicked, _) = click_card(&mut cols[2], id, lw == Some(false), |ui| {
                ui.label(egui::RichText::new("左 Win 键").size(13.0).color(MUTED));
                ui.add_space(2.0);
                ui.horizontal(|ui| {
                    let color = match lw {
                        Some(false) => GOOD,
                        _ => MUTED,
                    };
                    dot(ui, color, 8.0);
                    ui.label(
                        egui::RichText::new(match lw {
                            Some(true) => "已禁用",
                            Some(false) => "正常",
                            None => "—",
                        })
                        .size(20.0)
                        .strong()
                        .color(color),
                    );
                });
                ui.label(egui::RichText::new("点击切换").size(11.0).color(MUTED));
            });
            if clicked && !pending {
                let _ = tx.send(Command::LeftWin(!lw.unwrap_or(false)));
            }
        });
        ui.add_space(10.0);

        let tp = &shared.touchpad;
        card(ui, |ui| {
            let tp_right = format!(
                "{} · 最大 {}/5 指",
                clean_field(&tp.driver_version),
                tp.max_contacts.unwrap_or(0)
            );
            card_header(ui, "触控板（Precision Touchpad）", Some(tp_right.as_str()), ACCENT);
            ui.add_space(4.0);
            if !tp.available {
                ui.label(egui::RichText::new("未检测到 Synaptics 触控板").size(12.5).color(WARN));
            } else {
                kv_row(ui, "设备", &clean_field(&tp.device_name), TEXT);
                kv_row(
                    ui,
                    "驱动",
                    &format!(
                        "{} {} · {}",
                        clean_field(&tp.driver_provider),
                        clean_field(&tp.driver_version),
                        clean_field(&tp.driver_date)
                    ),
                    TEXT,
                );
                kv_row(
                    ui,
                    "Precision Touchpad",
                    if tp.ptp_supported {
                        if tp.ptp_enabled.unwrap_or(false) { "已启用" } else { "已关闭" }
                    } else { "不支持" },
                    if tp.ptp_supported && tp.ptp_enabled.unwrap_or(false) { GOOD } else { WARN },
                );
                let caps = format!(
                    "Usage 0x{:02X}/0x{:02X} · 报告 ID {} · {} 字节 · {} 指",
                    tp.hid_usage_page.unwrap_or(0),
                    tp.hid_usage.unwrap_or(0),
                    tp.report_id.unwrap_or(0),
                    tp.input_report_len.unwrap_or(0),
                    tp.max_contacts.unwrap_or(0)
                );
                kv_row(ui, "HID 多点触控", &caps, TEXT);
                let fw = tp.firmware_version.map(|v| v.to_string()).unwrap_or_else(|| "—".into());
                let sn = tp.serial_number.clone().unwrap_or_else(|| "—".into());
                kv_row(ui, "固件 / 序列号", &format!("{} / {}", fw, sn), TEXT);
                ui.add_space(8.0);
                let val_of = |key: &str| {
                    tp.ptp_settings
                        .iter()
                        .find(|s| s.key == key)
                        .map(|s| s.value)
                };
                let bool_items = [
                    ("TapsEnabled", "轻点单击"),
                    ("TapAndDrag", "轻点拖动"),
                    ("TwoFingerTapEnabled", "双指轻点右键"),
                    ("ZoomEnabled", "双指缩放"),
                    ("PanEnabled", "双指滚动"),
                    ("RightClickZoneEnabled", "右下角右键区"),
                    ("LeaveOnWithMouse", "外接鼠标时保持启用"),
                    ("ScrollDirection", "反转滚动方向"),
                ];
                ui.label(egui::RichText::new("Windows Precision Touchpad 设置").size(12.0).color(MUTED));
                ui.add_space(2.0);
                ui.horizontal_wrapped(|ui| {
                    for (key, label) in bool_items {
                        let on = val_of(key).unwrap_or(0) != 0;
                        if chip(ui, &format!("{label}: {}", if on { "开" } else { "关" }), on).clicked()
                            && !pending
                        {
                            let _ = tx.send(Command::TouchpadSetting {
                                key: key.to_string(),
                                value: if on { 0 } else { 1 },
                            });
                        }
                    }
                });
                ui.add_space(4.0);
                ui.horizontal_wrapped(|ui| {
                    ui.label(egui::RichText::new("灵敏度").size(12.0).color(MUTED));
                    for v in 0..=4i32 {
                        let on = val_of("AAPThreshold") == Some(v);
                        if chip(ui, &format!("{}", v + 1), on).clicked() && !pending {
                            let _ = tx.send(Command::TouchpadSetting {
                                key: "AAPThreshold".to_string(),
                                value: v,
                            });
                        }
                    }
                    ui.add_space(10.0);
                    ui.label(egui::RichText::new("光标速度").size(12.0).color(MUTED));
                    for v in [2i32, 5, 10, 15, 20] {
                        let on = val_of("CursorSpeed") == Some(v);
                        if chip(ui, &format!("{v}"), on).clicked() && !pending {
                            let _ = tx.send(Command::TouchpadSetting {
                                key: "CursorSpeed".to_string(),
                                value: v,
                            });
                        }
                    }
                });
                ui.add_space(6.0);
                ui.label(
                    egui::RichText::new("结论：驱动已原生暴露 5 指 Precision Touchpad（无需替换驱动）。上述设置经 SystemParametersInfo(SPI_SETTOUCHPADPARAMETERS) 实时应用并读回校验（旧版系统回退 HKCU）；如需自定义多指手势，可在用户态用 RawInput（Usage 0x0D/0x05）解析触点，无需重写 Synaptics SMBus 驱动。")
                        .size(11.5)
                        .color(MUTED),
                );
            }
        });
        ui.add_space(10.0);

        card(ui, |ui| {
            card_header(
                ui,
                "自适应亮度与 AC/DC 亮度",
                Some("当前电源方案 · 写入需管理员权限"),
                PURPLE,
            );
            ui.add_space(6.0);
            let adaptive = shared.adaptive_brightness;
            let (adaptive_txt, adaptive_col) = match adaptive {
                Some(true) => ("开", GOOD),
                Some(false) => ("关", MUTED),
                None => ("—", MUTED),
            };
            let id = ui.make_persistent_id("adaptive_brightness_toggle");
            let (clicked, _) = click_card(ui, id, adaptive == Some(true), |ui| {
                ui.horizontal(|ui| {
                    dot(
                        ui,
                        if adaptive == Some(true) { GOOD } else { MUTED },
                        8.0,
                    );
                    ui.label(
                        egui::RichText::new("Windows 自适应亮度")
                            .size(13.0)
                            .strong()
                            .color(TEXT),
                    );
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        ui.label(
                            egui::RichText::new(adaptive_txt)
                                .size(15.0)
                                .strong()
                                .color(adaptive_col),
                        );
                    });
                });
                ui.label(
                    egui::RichText::new("点击切换（同时写入 AC 与 DC）")
                        .size(11.0)
                        .color(MUTED),
                );
            });
            if clicked && !pending {
                let _ = tx.send(Command::AdaptiveBrightness(!adaptive.unwrap_or(false)));
            }
            ui.add_space(8.0);
            ui.spacing_mut().slider_width = (ui.available_width() - 110.0).max(140.0);
            ui.label(
                egui::RichText::new(format!(
                    "AC 接通电源亮度  {}%",
                    self.ac_brightness.round().clamp(0.0, 100.0) as u8
                ))
                .size(13.0)
                .strong()
                .color(TEXT),
            );
            let ac_resp = ui.add(
                egui::Slider::new(&mut self.ac_brightness, 0.0..=100.0)
                    .step_by(1.0)
                    .suffix("%"),
            );
            if ac_resp.changed() {
                self.acdc_dirty = true;
            }
            ui.add_space(2.0);
            ui.label(
                egui::RichText::new(format!(
                    "DC 电池供电亮度  {}%",
                    self.dc_brightness.round().clamp(0.0, 100.0) as u8
                ))
                .size(13.0)
                .strong()
                .color(TEXT),
            );
            let dc_resp = ui.add(
                egui::Slider::new(&mut self.dc_brightness, 0.0..=100.0)
                    .step_by(1.0)
                    .suffix("%"),
            );
            if dc_resp.changed() {
                self.acdc_dirty = true;
            }
            ui.add_space(6.0);
            ui.horizontal_wrapped(|ui| {
                if primary_button(ui, "应用 AC/DC 亮度").clicked() && !pending {
                    let _ = tx.send(Command::BrightnessAcDc {
                        ac: self.ac_brightness.round().clamp(0.0, 100.0) as u8,
                        dc: self.dc_brightness.round().clamp(0.0, 100.0) as u8,
                    });
                    self.acdc_dirty = false;
                }
                if ghost_button(ui, "恢复当前值").clicked() {
                    if let Some((ac, dc)) = shared.brightness_ac_dc {
                        self.ac_brightness = ac as f32;
                        self.dc_brightness = dc as f32;
                        self.acdc_dirty = false;
                    }
                }
                if self.acdc_dirty {
                    ui.label(
                        egui::RichText::new("有未应用的修改")
                            .size(11.5)
                            .color(WARN),
                    );
                }
            });
            ui.add_space(4.0);
            ui.label(
                egui::RichText::new(
                    "AC=接通电源, DC=电池供电；仅修改当前电源方案的显示亮度设置",
                )
                .size(11.5)
                .color(MUTED),
            );
        });
        ui.add_space(10.0);

        card(ui, |ui| {
            card_header(ui, "显示面板信息", Some("SMBIOS / WMI 只读"), PURPLE);
            ui.add_space(6.0);
            if s.inventory.displays.is_empty() {
                ui.label(egui::RichText::new("未检测到显示器信息").size(13.0).color(MUTED));
            }
            for (i, d) in s.inventory.displays.iter().enumerate() {
                if i > 0 {
                    ui.add_space(4.0);
                    ui.separator();
                }
                if s.inventory.displays.len() > 1 {
                    ui.label(
                        egui::RichText::new(format!("显示器 {}", i + 1))
                            .size(12.0)
                            .strong()
                            .color(ACCENT),
                    );
                }
                kv_row(ui, "厂商", &clean_field(&d.manufacturer), TEXT);
                kv_row(ui, "型号", &clean_field(&d.product), TEXT);
                kv_row(ui, "序列号", &clean_field(&d.serial), TEXT);
                let year = match d.year {
                    Some(y) if y > 0 => format!("{y}"),
                    _ => "—".into(),
                };
                kv_row(ui, "年份", &year, TEXT);
                let res = if d.width > 0 && d.height > 0 {
                    format!("{} × {}", d.width, d.height)
                } else {
                    "—".into()
                };
                kv_row(ui, "分辨率", &res, TEXT);
                let hz = if d.refresh_hz > 0 {
                    format!("{} Hz", d.refresh_hz)
                } else {
                    "—".into()
                };
                kv_row(ui, "刷新率", &hz, TEXT);
            }
        });
        ui.add_space(10.0);
    }

    fn page_audio(
        &mut self,
        ui: &mut egui::Ui,
        pending: bool,
        tx: &Sender<Command>,
        shared: &Shared,
    ) {
        let audio = &shared.audio;
        card(ui, |ui| {
            card_header(
                ui,
                "音频输出（Windows Core Audio）",
                Some("默认播放设备 · 只读枚举"),
                ACCENT,
            );
            ui.add_space(6.0);
            if !audio.available {
                let msg = if audio.device_name.is_none() && audio.devices.is_empty() {
                    "未读取到可用的默认播放设备（Core Audio 不可用、未连接输出设备，或仍在读取中）"
                } else {
                    "默认播放设备当前不可控（Core Audio 音量接口不可用）"
                };
                ui.label(egui::RichText::new(msg).size(12.5).color(WARN));
                ui.add_space(4.0);
            }
            let dev_name = audio.device_name.as_deref().unwrap_or("—");
            kv_row(
                ui,
                "默认播放设备",
                dev_name,
                if audio.available { GOOD } else { MUTED },
            );
            let ch_txt = match audio.channels {
                Some(c) => format!("{c} 声道"),
                None => "—".into(),
            };
            kv_row(ui, "声道", &ch_txt, TEXT);
            let muted = audio.muted.unwrap_or(false);
            let vol_cur = audio
                .volume_pct
                .map(|v| format!("{v}%"))
                .unwrap_or_else(|| "—".into());
            kv_row(
                ui,
                "当前音量 / 静音",
                &format!("{vol_cur} · {}", if muted { "已静音" } else { "未静音" }),
                if muted { WARN } else { TEXT },
            );
            ui.add_space(6.0);
            progress(
                ui,
                self.audio_volume / 100.0,
                if muted { WARN } else { ACCENT },
                8.0,
            );
            ui.add_space(6.0);
            ui.spacing_mut().slider_width = (ui.available_width() - 80.0).max(140.0);
            let resp = ui.add(
                egui::Slider::new(&mut self.audio_volume, 0.0..=100.0)
                    .step_by(1.0)
                    .suffix("%"),
            );
            if resp.changed() {
                self.audio_dirty = true;
            }
            ui.add_space(4.0);
            ui.horizontal_wrapped(|ui| {
                ui.add_enabled_ui(!pending, |ui| {
                    if primary_button(ui, "应用音量").clicked() {
                        let _ = tx.send(Command::AudioVolume(
                            self.audio_volume.round().clamp(0.0, 100.0) as u8,
                        ));
                        self.audio_dirty = false;
                    }
                    ui.label(egui::RichText::new("快捷").size(12.0).color(MUTED));
                    for v in [20u8, 50, 75, 100] {
                        let active = audio.volume_pct == Some(v);
                        if chip(ui, &format!("{v}%"), active).clicked() {
                            self.audio_volume = v as f32;
                            self.audio_dirty = false;
                            let _ = tx.send(Command::AudioVolume(v));
                        }
                    }
                    if ghost_button(ui, "恢复当前值").clicked() {
                        if let Some(v) = audio.volume_pct {
                            self.audio_volume = v as f32;
                            self.audio_dirty = false;
                        }
                    }
                });
                if self.audio_dirty && !pending {
                    ui.label(egui::RichText::new("有未应用的修改").size(11.5).color(WARN));
                }
            });
            ui.add_space(6.0);
            sub_card(ui, |ui| {
                ui.horizontal(|ui| {
                    dot(ui, if muted { WARN } else { GOOD }, 8.0);
                    ui.label(
                        egui::RichText::new(if muted { "已静音" } else { "未静音" })
                            .size(13.5)
                            .strong()
                            .color(if muted { WARN } else { GOOD }),
                    );
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        ui.add_enabled_ui(!pending, |ui| {
                            let label = if muted { "取消静音" } else { "静音" };
                            let (fill, stroke, text_col) = if muted {
                                (ACCENT, ACCENT, INK)
                            } else {
                                (egui::Color32::from_rgb(48, 36, 22), WARN, WARN)
                            };
                            let btn = ui.add(
                                egui::Button::new(
                                    egui::RichText::new(label).size(13.0).strong().color(text_col),
                                )
                                .fill(fill)
                                .stroke(egui::Stroke::new(1.0_f32, stroke))
                                .corner_radius(8)
                                .min_size(egui::vec2(0.0, 30.0)),
                            );
                            if btn.clicked() {
                                let _ = tx.send(Command::AudioMute(!muted));
                            }
                        });
                    });
                });
                ui.label(
                    egui::RichText::new("点击切换默认播放设备的静音状态")
                        .size(11.0)
                        .color(MUTED),
                );
            });
            ui.add_space(6.0);
            ui.label(egui::RichText::new("活动播放设备").size(12.0).strong().color(TEXT));
            if audio.devices.is_empty() {
                ui.label(
                    egui::RichText::new("未枚举到活动播放设备")
                        .size(12.0)
                        .color(MUTED),
                );
            } else {
                for dev in &audio.devices {
                    ui.horizontal(|ui| {
                        dot(ui, if dev.is_default { GOOD } else { MUTED }, 7.0);
                        ui.label(
                            egui::RichText::new(&dev.name)
                                .size(12.5)
                                .strong()
                                .color(if dev.is_default { TEXT } else { MUTED }),
                        );
                        if dev.is_default {
                            pill(ui, "默认", GOOD);
                        }
                    });
                }
            }
            ui.add_space(4.0);
            ui.label(
                egui::RichText::new(
                    "默认播放设备可在 Windows 声音设置中切换；此处控制默认输出设备音量/静音",
                )
                .size(11.5)
                .color(MUTED),
            );
            for note in &audio.notes {
                ui.label(
                    egui::RichText::new(format!("· {note}"))
                        .size(11.0)
                        .color(MUTED),
                );
            }
        });
        ui.add_space(10.0);

        let sb = &shared.sb;
        card(ui, |ui| {
            card_header(
                ui,
                "Sound Blaster Connect",
                Some("Creative UWP · UI Automation"),
                PURPLE,
            );
            ui.add_space(6.0);
            if !sb.installed {
                ui.label(
                    egui::RichText::new(
                        "未检测到 Sound Blaster Connect（CreativeTechnologyLtd.SoundBlasterConnect）UWP 包；请先安装 Creative 官方应用与 APO 驱动。",
                    )
                    .size(12.5)
                    .color(WARN),
                );
                ui.add_space(4.0);
            }
            ui.horizontal_wrapped(|ui| {
                pill(
                    ui,
                    if sb.installed { "已安装" } else { "未安装" },
                    if sb.installed { GOOD } else { MUTED },
                );
                pill(
                    ui,
                    if sb.app_running { "应用运行中" } else { "应用未运行" },
                    if sb.app_running { GOOD } else { MUTED },
                );
                pill(
                    ui,
                    if sb.service_running { "服务运行中" } else { "服务未运行" },
                    if sb.service_running { GOOD } else { WARN },
                );
            });
            ui.add_space(6.0);
            let enabled = sb.enabled;
            sub_card(ui, |ui| {
                ui.horizontal(|ui| {
                    let (on_txt, on_col) = match enabled {
                        Some(true) => ("开", GOOD),
                        Some(false) => ("关", MUTED),
                        None => ("—", MUTED),
                    };
                    dot(ui, if enabled == Some(true) { GOOD } else { MUTED }, 8.0);
                    ui.label(
                        egui::RichText::new("BlasterX Acoustic Engine 主开关")
                            .size(13.5)
                            .strong()
                            .color(TEXT),
                    );
                    ui.label(egui::RichText::new(on_txt).size(14.0).strong().color(on_col));
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        ui.add_enabled_ui(!pending && sb.installed, |ui| {
                            let label = match enabled {
                                Some(true) => "关闭",
                                Some(false) => "开启",
                                None => "开启主开关",
                            };
                            if primary_button(ui, label).clicked() {
                                let target = !enabled.unwrap_or(false);
                                let _ = tx.send(Command::SbSetEnabled(target));
                            }
                        });
                    });
                });
                ui.label(
                    egui::RichText::new(match enabled {
                        Some(true) => "当前已开启 · 点击关闭",
                        Some(false) => "当前已关闭 · 点击开启",
                        None => "未能读取当前状态 · 可尝试点击开启主开关",
                    })
                    .size(11.0)
                    .color(MUTED),
                );
            });
            ui.add_space(6.0);
            ui.label(
                egui::RichText::new("配置文件（SBX Profile）")
                    .size(12.0)
                    .strong()
                    .color(TEXT),
            );
            if sb.profiles.is_empty() {
                ui.label(
                    egui::RichText::new("未读取到可用配置文件（应用未运行或未安装）")
                        .size(12.0)
                        .color(MUTED),
                );
            } else {
                ui.add_enabled_ui(!pending && sb.installed, |ui| {
                    ui.horizontal_wrapped(|ui| {
                        for profile in &sb.profiles {
                            let active = sb.profile.as_deref() == Some(profile.as_str());
                            if chip(ui, profile, active).clicked() {
                                let _ = tx.send(Command::SbSetProfile(profile.clone()));
                            }
                        }
                    });
                });
            }
            let cur_prof = sb
                .profile
                .as_deref()
                .unwrap_or("—（应用未运行时无法实时读取）");
            kv_row(
                ui,
                "当前配置",
                cur_prof,
                if sb.profile.is_some() { PURPLE } else { MUTED },
            );
            ui.add_space(4.0);
            ui.add_enabled_ui(!pending && sb.installed, |ui| {
                if primary_button(ui, "打开 Sound Blaster Connect").clicked() {
                    let _ = tx.send(Command::SbLaunch);
                }
            });
            ui.add_space(6.0);
            if let Some(dev) = sb.active_device.as_deref() {
                kv_row(ui, "活动播放端点", dev, TEXT);
            }
            ui.label(
                egui::RichText::new(
                    "通过官方 Sound Blaster Connect 应用/UI Automation 切换 SBX 音效与配置，操作时可能短暂弹出官方应用窗口",
                )
                .size(11.5)
                .color(MUTED),
            );
            for note in &sb.notes {
                ui.label(
                    egui::RichText::new(format!("· {note}"))
                        .size(11.0)
                        .color(MUTED),
                );
            }
        });
        ui.add_space(10.0);
    }

    fn page_network(
        ui: &mut egui::Ui,
        s: &EcSnapshot,
        pending: bool,
        tx: &Sender<Command>,
        shared: &Shared,
    ) {
        card(ui, |ui| {
            card_header(ui, "无线与蓝牙开关", Some("Windows 无线电 API"), ACCENT);
            ui.add_space(6.0);
            let ordered: Vec<&sysctl::RadioSwitch> = shared
                .radios
                .iter()
                .filter(|r| r.kind == "wifi")
                .chain(shared.radios.iter().filter(|r| r.kind == "bluetooth"))
                .collect();
            if ordered.is_empty() {
                ui.horizontal(|ui| {
                    dot(
                        ui,
                        match s.wifi_on {
                            Some(true) => GOOD,
                            _ => MUTED,
                        },
                        10.0,
                    );
                    ui.label(
                        egui::RichText::new(fmt_bool(s.wifi_on, "WiFi 已开启", "WiFi 已关闭"))
                            .size(14.0)
                            .strong()
                            .color(match s.wifi_on {
                                Some(true) => GOOD,
                                _ => MUTED,
                            }),
                    );
                });
                ui.add_space(4.0);
                ui.label(
                    egui::RichText::new("未读取到 Windows 无线电设备（需要管理员权限）")
                        .size(11.5)
                        .color(WARN),
                );
            } else {
                for radio in ordered {
                    let is_wifi = radio.kind == "wifi";
                    let kind_label = if is_wifi { "WiFi" } else { "蓝牙" };
                    let (state_txt, state_col) = if radio.on {
                        ("开", GOOD)
                    } else {
                        ("关", MUTED)
                    };
                    sub_card(ui, |ui| {
                        ui.horizontal(|ui| {
                            dot(ui, if radio.on { GOOD } else { MUTED }, 8.0);
                            ui.label(
                                egui::RichText::new(kind_label)
                                    .size(13.5)
                                    .strong()
                                    .color(TEXT),
                            );
                            ui.label(
                                egui::RichText::new(&radio.name)
                                    .size(11.5)
                                    .color(MUTED),
                            );
                            ui.with_layout(
                                egui::Layout::right_to_left(egui::Align::Center),
                                |ui| {
                                    ui.label(
                                        egui::RichText::new(state_txt)
                                            .size(13.0)
                                            .strong()
                                            .color(state_col),
                                    );
                                },
                            );
                        });
                        ui.add_space(4.0);
                        ui.horizontal(|ui| {
                            let btn_txt = if radio.on {
                                format!("关闭 {kind_label}")
                            } else {
                                format!("开启 {kind_label}")
                            };
                            let (fill, stroke, text_col) = if radio.on {
                                (
                                    egui::Color32::from_rgb(48, 36, 22),
                                    WARN,
                                    WARN,
                                )
                            } else {
                                (ACCENT, ACCENT, INK)
                            };
                            let btn = ui.add(
                                egui::Button::new(
                                    egui::RichText::new(btn_txt)
                                        .size(13.0)
                                        .strong()
                                        .color(text_col),
                                )
                                .fill(fill)
                                .stroke(egui::Stroke::new(1.0_f32, stroke))
                                .corner_radius(8)
                                .min_size(egui::vec2(0.0, 30.0)),
                            );
                            if btn.clicked() && !pending {
                                if is_wifi {
                                    let _ = tx.send(Command::SetWifi(!radio.on));
                                } else {
                                    let _ = tx.send(Command::SetBluetooth(!radio.on));
                                }
                            }
                            ui.label(
                                egui::RichText::new(if radio.on {
                                    "点击关闭无线电"
                                } else {
                                    "点击开启无线电"
                                })
                                .size(11.0)
                                .color(MUTED),
                            );
                        });
                    });
                }
            }
            ui.add_space(4.0);
            ui.label(
                egui::RichText::new("关闭 WiFi 会断开无线网络，可在 2 秒后重新开启")
                    .size(11.5)
                    .color(MUTED),
            );
        });
        ui.add_space(10.0);

        card(ui, |ui| {
            let cnt = format!("{} 个已配对设备", shared.bluetooth.len());
            ui.horizontal(|ui| {
                dot(ui, ACCENT, 8.0);
                ui.label(
                    egui::RichText::new("蓝牙设备管理")
                        .size(15.0)
                        .strong()
                        .color(TEXT),
                );
                ui.label(egui::RichText::new(cnt.as_str()).size(11.0).color(MUTED));
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    if ui.button("打开蓝牙设置").clicked() {
                        let _ = bluetooth::open_settings();
                    }
                });
            });
            ui.add_space(6.0);
            if shared.bluetooth.is_empty() {
                ui.label(
                    egui::RichText::new("未读取到已配对蓝牙设备（可能蓝牙已关闭或无配对记录）")
                        .size(12.5)
                        .color(MUTED),
                );
            }
            for dev in &shared.bluetooth {
                sub_card(ui, |ui| {
                    ui.horizontal(|ui| {
                        dot(ui, if dev.connected { GOOD } else { MUTED }, 8.0);
                        ui.label(
                            egui::RichText::new(clean_field(&dev.name))
                                .size(13.5)
                                .strong()
                                .color(TEXT),
                        );
                        pill(
                            ui,
                            if dev.connected { "已连接" } else { "已配对" },
                            if dev.connected { GOOD } else { MUTED },
                        );
                    });
                    ui.label(
                        egui::RichText::new(format!("地址 {}", dev.address))
                            .size(11.5)
                            .color(MUTED),
                    );
                });
                ui.add_space(4.0);
            }
            ui.label(
                egui::RichText::new("连接/断开/配对/移除此处设备请在 Windows 蓝牙设置中操作；上方无线电开关可快速开关蓝牙。")
                    .size(11.5)
                    .color(MUTED),
            );
        });
        ui.add_space(10.0);

        card(ui, |ui| {
            card_header(ui, "网络设置入口", Some("IP / DNS / 代理 / 高级配置"), ACCENT);
            ui.add_space(4.0);
            ui.horizontal_wrapped(|ui| {
                if primary_button(ui, "打开 Wi-Fi 设置").clicked() {
                    let _ = std::process::Command::new("explorer.exe")
                        .arg("ms-settings:network-wifi")
                        .spawn();
                }
                if ui.button("打开网络状态").clicked() {
                    let _ = std::process::Command::new("explorer.exe")
                        .arg("ms-settings:network-status")
                        .spawn();
                }
                if ui.button("适配器设置 (ncpa.cpl)").clicked() {
                    let _ = std::process::Command::new("control.exe")
                        .arg("ncpa.cpl")
                        .spawn();
                }
            });
            ui.label(
                egui::RichText::new("静态 IP、网关、DNS、代理与高级网卡属性可在 Windows 设置/适配器属性中修改；本页负责展示全部有线/无线网卡信息、无线电开关与网卡启停。")
                    .size(11.5)
                    .color(MUTED),
            );
        });
        ui.add_space(10.0);

        card(ui, |ui| {
            let cnt = format!("{} 个适配器", shared.net.len());
            ui.horizontal(|ui| {
                dot(ui, ACCENT, 8.0);
                ui.label(
                    egui::RichText::new("网络适配器（网卡）")
                        .size(15.0)
                        .strong()
                        .color(TEXT),
                );
                ui.label(egui::RichText::new(cnt.as_str()).size(11.0).color(MUTED));
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    ui.add_enabled_ui(!pending, |ui| {
                        let btn = ui.add(
                            egui::Button::new(egui::RichText::new("刷新").size(12.5).color(TEXT))
                                .corner_radius(8)
                                .min_size(egui::vec2(0.0, 28.0)),
                        );
                        if btn.clicked() {
                            let _ = tx.send(Command::RefreshNet);
                        }
                    });
                });
            });
            ui.add_space(6.0);
            if shared.net.is_empty() {
                ui.label(
                    egui::RichText::new("未枚举到网卡（可能需要管理员权限）")
                        .size(12.5)
                        .color(WARN),
                );
            }
            for adapter in &shared.net {
                let st_col = if adapter.is_up {
                    GOOD
                } else if adapter.admin_up {
                    WARN
                } else {
                    MUTED
                };
                let st_txt = if !adapter.status.trim().is_empty() {
                    clean_field(&adapter.status)
                } else if adapter.is_up {
                    "Up".into()
                } else if adapter.admin_up {
                    "Disconnected".into()
                } else {
                    "Disabled".into()
                };
                sub_card(ui, |ui| {
                    ui.horizontal(|ui| {
                        dot(ui, st_col, 8.0);
                        ui.label(
                            egui::RichText::new(clean_field(&adapter.name))
                                .size(13.5)
                                .strong()
                                .color(TEXT),
                        );
                        pill(ui, &st_txt, st_col);
                        if adapter.wireless {
                            pill(ui, "WLAN", ACCENT);
                        }
                    });
                    ui.label(
                        egui::RichText::new(clean_field(&adapter.description))
                            .size(11.5)
                            .color(MUTED),
                    );
                    ui.add_space(4.0);
                    let admin_txt = if adapter.admin_up { "已启用" } else { "已禁用" };
                    kv_row(
                        ui,
                        "管理状态",
                        admin_txt,
                        if adapter.admin_up { GOOD } else { WARN },
                    );
                    let speed = if adapter.link_speed.trim().is_empty() {
                        "—".to_string()
                    } else {
                        clean_field(&adapter.link_speed)
                    };
                    kv_row(ui, "速率", &speed, TEXT);
                    let mac = if adapter.mac.trim().is_empty() {
                        "—".to_string()
                    } else {
                        clean_field(&adapter.mac)
                    };
                    kv_row(ui, "MAC", &mac, TEXT);
                    let v4 = if adapter.ipv4.is_empty() {
                        "—".into()
                    } else {
                        adapter.ipv4.join(", ")
                    };
                    kv_block(ui, "IPv4", &v4, TEXT);
                    let v6 = if adapter.ipv6.is_empty() {
                        "—".into()
                    } else {
                        let mut s = adapter
                            .ipv6
                            .iter()
                            .take(2)
                            .cloned()
                            .collect::<Vec<_>>()
                            .join(", ");
                        if adapter.ipv6.len() > 2 {
                            let _ = write!(s, " 等 {} 项", adapter.ipv6.len());
                        }
                        s
                    };
                    kv_block(ui, "IPv6", &v6, TEXT);
                    let gw = if adapter.gateways.is_empty() {
                        "—".into()
                    } else {
                        adapter.gateways.join(", ")
                    };
                    kv_block(ui, "网关", &gw, TEXT);
                    let dns = if adapter.dns.is_empty() {
                        "—".into()
                    } else {
                        adapter.dns.join(", ")
                    };
                    kv_block(ui, "DNS", &dns, TEXT);
                    kv_row(ui, "DHCP", if adapter.dhcp { "是" } else { "否" }, TEXT);
                    if adapter.wireless {
                        let ssid = adapter
                            .ssid
                            .as_deref()
                            .map(str::trim)
                            .filter(|s| !s.is_empty())
                            .unwrap_or("未连接");
                        let sig = adapter
                            .signal_pct
                            .map(|p| format!("{p}%"))
                            .unwrap_or_else(|| "—".into());
                        kv_row(ui, "无线 SSID / 信号", &format!("{ssid} · {sig}"), TEXT);
                    }
                    if adapter.rx_bytes.is_some() || adapter.tx_bytes.is_some() {
                        let traffic = fmt_traffic(adapter.rx_bytes, adapter.tx_bytes);
                        kv_row(ui, "流量（接收 / 发送）", &traffic, TEXT);
                    }
                    ui.add_space(4.0);
                    ui.horizontal_wrapped(|ui| {
                        ui.add_enabled_ui(!pending, |ui| {
                            let (label, fill, stroke, text_col) = if adapter.admin_up {
                                (
                                    "禁用网卡",
                                    egui::Color32::from_rgb(48, 36, 22),
                                    WARN,
                                    WARN,
                                )
                            } else {
                                ("启用网卡", ACCENT, ACCENT, INK)
                            };
                            let btn = ui.add(
                                egui::Button::new(
                                    egui::RichText::new(label)
                                        .size(13.0)
                                        .strong()
                                        .color(text_col),
                                )
                                .fill(fill)
                                .stroke(egui::Stroke::new(1.0_f32, stroke))
                                .corner_radius(8)
                                .min_size(egui::vec2(0.0, 30.0)),
                            );
                            if btn.clicked() {
                                let _ = tx.send(Command::NetAdapterEnabled {
                                    name: adapter.name.clone(),
                                    enabled: !adapter.admin_up,
                                });
                            }
                        });
                        if adapter.wireless && adapter.is_up {
                            ui.label(
                                egui::RichText::new("禁用 WLAN 会断开当前无线网络")
                                    .size(11.5)
                                    .color(WARN),
                            );
                        }
                    });
                });
                ui.add_space(6.0);
            }
            ui.label(
                egui::RichText::new("启用/禁用网卡需要管理员权限；操作会短暂中断该网卡的网络连接")
                    .size(11.5)
                    .color(MUTED),
            );
        });
        ui.add_space(10.0);

    }

    fn page_hardware(
        ui: &mut egui::Ui,
        s: &EcSnapshot,
        pending: bool,
        tx: &Sender<Command>,
        shared: &Shared,
    ) {
        let inv = &s.inventory;
        card(ui, |ui| {
            card_header(ui, "平台", None, ACCENT);
            ui.add_space(6.0);
            kv_row(ui, "处理器", &clean_field(&inv.cpu_name), TEXT);
            let ct = match (inv.cpu_cores, inv.cpu_threads) {
                (c, t) if c > 0 || t > 0 => format!("{c} 核 / {t} 线程"),
                _ => "—".into(),
            };
            kv_row(ui, "核心 / 线程", &ct, TEXT);
            let mhz = if inv.cpu_max_mhz > 0 {
                format!("{} MHz", inv.cpu_max_mhz)
            } else {
                "—".into()
            };
            kv_row(ui, "最高频率", &mhz, TEXT);
            kv_row(ui, "主板厂商", &clean_field(&inv.board_manufacturer), TEXT);
            kv_row(ui, "主板型号", &clean_field(&inv.board_product), TEXT);
            kv_row(ui, "BIOS 版本", &clean_field(&inv.bios_version), TEXT);
        });
        ui.add_space(10.0);

        card(ui, |ui| {
            let cnt = format!("{} 个插槽", inv.memory.len());
            card_header(ui, "内存模块", Some(cnt.as_str()), PURPLE);
            ui.add_space(6.0);
            if inv.memory.is_empty() {
                ui.label(
                    egui::RichText::new("未检测到内存模块信息")
                        .size(13.0)
                        .color(MUTED),
                );
            }
            for m in &inv.memory {
                sub_card(ui, |ui| {
                    ui.horizontal(|ui| {
                        let loc = if m.locator.trim().is_empty() {
                            "内存模块"
                        } else {
                            m.locator.trim()
                        };
                        ui.label(egui::RichText::new(loc).size(13.0).strong().color(TEXT));
                        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                            let cap = if m.capacity_gb > 0 {
                                format!("{} GB", m.capacity_gb)
                            } else {
                                "—".into()
                            };
                            ui.label(egui::RichText::new(cap).size(16.0).strong().color(ACCENT));
                        });
                    });
                    ui.label(
                        egui::RichText::new(format!(
                            "{}  ·  {}",
                            clean_field(&m.manufacturer),
                            clean_field(&m.part_number)
                        ))
                        .size(12.0)
                        .color(MUTED),
                    );
                    let mut spd = match (m.speed_mts, m.configured_mts) {
                        (a, b) if a > 0 && b > 0 => {
                            format!("标称 {a} MT/s  ·  运行 {b} MT/s")
                        }
                        (a, _) if a > 0 => format!("标称 {a} MT/s"),
                        (_, b) if b > 0 => format!("运行 {b} MT/s"),
                        _ => "频率 —".into(),
                    };
                    if m.configured_voltage_mv > 0 {
                        let _ = write!(spd, "  ·  电压 {:.2} V", m.configured_voltage_mv as f32 / 1000.0);
                    }
                    ui.label(egui::RichText::new(spd).size(12.0).color(MUTED));
                });
                ui.add_space(6.0);
            }
        });
        ui.add_space(10.0);

        card(ui, |ui| {
            let cnt = format!("{} 个设备", shared.disks.len());
            card_header(ui, "磁盘（NVMe / HDD）", Some(cnt.as_str()), ACCENT);
            ui.add_space(6.0);
            if shared.disks.is_empty() {
                ui.label(
                    egui::RichText::new("未检测到磁盘（需要管理员权限读取 Storage WMI / NVMe SMART）")
                        .size(12.5)
                        .color(WARN),
                );
            }
            for d in &shared.disks {
                let hcol = disk_health_color(&d.health);
                sub_card(ui, |ui| {
                    ui.horizontal(|ui| {
                        dot(ui, hcol, 8.0);
                        ui.label(
                            egui::RichText::new(clean_field(&d.name))
                                .size(13.5)
                                .strong()
                                .color(TEXT),
                        );
                        if !d.bus.trim().is_empty() {
                            pill(ui, &clean_field(&d.bus), ACCENT);
                        }
                        if !d.media.trim().is_empty() {
                            pill(ui, &clean_field(&d.media), PURPLE);
                        }
                        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                            let t = d
                                .temperature_c
                                .map(|v| format!("{v} °C"))
                                .unwrap_or_else(|| "—".into());
                            ui.label(
                                egui::RichText::new(t)
                                    .size(20.0)
                                    .strong()
                                    .color(disk_temp_color(d.temperature_c)),
                            );
                        });
                    });
                    let cap_fw = format!(
                        "{} · 固件 {}",
                        fmt_bytes(d.size_bytes),
                        clean_field(&d.firmware)
                    );
                    kv_row(ui, "容量 / 固件", &cap_fw, TEXT);
                    kv_row(ui, "健康状态", &clean_field(&d.health), hcol);
                    kv_row(
                        ui,
                        "设备温度",
                        &d.temperature_c
                            .map(|v| format!("{v} °C"))
                            .unwrap_or_else(|| "未上报".into()),
                        disk_temp_color(d.temperature_c),
                    );
                    if let Some(w) = d.wear_pct {
                        let col = if w >= 90 {
                            DANGER
                        } else if w >= 70 {
                            WARN
                        } else {
                            TEXT
                        };
                        kv_row(ui, "寿命已用", &format!("{w}%"), col);
                    }
                    if let Some(s) = d.available_spare_pct {
                        kv_row(
                            ui,
                            "可用备用",
                            &format!("{s}%"),
                            if s < 10 { WARN } else { TEXT },
                        );
                    }
                    if let Some(cw) = d.critical_warning {
                        let (txt, col) = if cw == 0 {
                            ("无".to_string(), GOOD)
                        } else {
                            (format!("0x{cw:02X}"), DANGER)
                        };
                        kv_row(ui, "NVMe 严重警告", &txt, col);
                    }
                    let mut smart: Vec<String> = Vec::new();
                    if let Some(h) = d.power_on_hours {
                        smart.push(format!("通电 {h} 小时"));
                    }
                    if let Some(c) = d.power_cycles {
                        smart.push(format!("通电 {c} 次"));
                    }
                    if let Some(u) = d.unsafe_shutdowns {
                        smart.push(format!("异常断电 {u} 次"));
                    }
                    if let Some(c) = d.start_stop_cycles {
                        smart.push(format!("启停 {c} 次"));
                    }
                    if let Some(c) = d.load_unload_cycles {
                        smart.push(format!("磁头加载/卸载 {c} 次"));
                    }
                    if !smart.is_empty() {
                        kv_block(ui, "SMART 统计", &smart.join(" · "), TEXT);
                    }
                    let mut errs: Vec<String> = Vec::new();
                    if let Some(v) = d.media_errors {
                        errs.push(format!("媒体/不可纠正错误 {v}"));
                    }
                    if let Some(v) = d.read_errors {
                        errs.push(format!("读取错误 {v}"));
                    }
                    if let Some(v) = d.write_errors {
                        errs.push(format!("写入错误 {v}"));
                    }
                    if !errs.is_empty() {
                        let bad = d
                            .media_errors
                            .or(d.read_errors)
                            .or(d.write_errors)
                            .unwrap_or(0)
                            > 0;
                        kv_block(ui, "错误计数", &errs.join(" · "), if bad { WARN } else { TEXT });
                    }
                    if d.data_read_bytes.is_some() || d.data_written_bytes.is_some() {
                        let rb = d.data_read_bytes.map(fmt_bytes).unwrap_or_else(|| "—".into());
                        let wb = d
                            .data_written_bytes
                            .map(fmt_bytes)
                            .unwrap_or_else(|| "—".into());
                        kv_row(ui, "累计读取 / 写入", &format!("{rb} / {wb}"), TEXT);
                    }
                });
                ui.add_space(6.0);
            }
            ui.separator();
            ui.add_space(4.0);
            let idle_label = |v: Option<u32>| match v {
                Some(0) => "从不".to_string(),
                Some(s) => format!("{} 分钟", (s + 59) / 60),
                None => "—".to_string(),
            };
            kv_row(
                ui,
                "机械硬盘空闲关闭（电源计划）",
                &format!(
                    "AC {} · DC {}",
                    idle_label(shared.disk_idle_ac),
                    idle_label(shared.disk_idle_dc)
                ),
                TEXT,
            );
            let to_min = |v: Option<u32>| {
                v.map(|s| if s == 0 { 0 } else { (s + 59) / 60 })
            };
            let ac_min = to_min(shared.disk_idle_ac);
            let dc_min = to_min(shared.disk_idle_dc);
            ui.horizontal_wrapped(|ui| {
                ui.label(egui::RichText::new("同时设置 AC/DC").size(12.0).color(MUTED));
                for mins in [0u32, 1, 5, 10, 20, 30] {
                    let active = ac_min == Some(mins) && dc_min == Some(mins);
                    let label = if mins == 0 {
                        "从不".to_string()
                    } else {
                        format!("{mins} 分钟")
                    };
                    if chip(ui, &label, active).clicked() && !pending {
                        let _ = tx.send(Command::SetDiskIdle(mins * 60));
                    }
                }
            });
            ui.label(
                egui::RichText::new("通过 Windows 电源计划 SUB_DISK / DISKIDLE 调整机械硬盘空闲停转时间；0 = 从不关闭，NVMe 不受此项影响。")
                    .size(11.5)
                    .color(MUTED),
            );
        });
        ui.add_space(10.0);

        card(ui, |ui| {
            let cnt = format!("{} 个适配器", inv.gpus.len());
            card_header(ui, "显卡", Some(cnt.as_str()), PURPLE);
            ui.add_space(6.0);
            if inv.gpus.is_empty() {
                ui.label(egui::RichText::new("未检测到显卡信息").size(13.0).color(MUTED));
            }
            for g in &inv.gpus {
                sub_card(ui, |ui| {
                    ui.label(
                        egui::RichText::new(clean_field(&g.name))
                            .size(14.0)
                            .strong()
                            .color(TEXT),
                    );
                    ui.label(
                        egui::RichText::new(format!(
                            "驱动版本  {}",
                            clean_field(&g.driver_version)
                        ))
                        .size(12.0)
                        .color(MUTED),
                    );
                });
                ui.add_space(6.0);
            }
            sub_card(ui, |ui| {
                ui.horizontal(|ui| {
                    dot(ui, PURPLE, 8.0);
                    ui.label(
                        egui::RichText::new("NVML 实时遥测")
                            .size(13.0)
                            .strong()
                            .color(TEXT),
                    );
                });
                ui.add_space(4.0);
                ui.columns(2, |cols| {
                    let c = &mut cols[0];
                    let gt = match s.gpu_temp_c {
                        Some(t) => format!("{t} °C"),
                        None => "—".into(),
                    };
                    kv_row(c, "温度", &gt, TEXT);
                    kv_row(c, "核心频率", &fmt_u(s.gpu_freq_mhz, " MHz"), TEXT);
                    kv_row(c, "显存频率", &fmt_u(s.gpu_mem_freq_mhz, " MHz"), TEXT);
                    let c = &mut cols[1];
                    kv_row(c, "功率", &fmt_f(s.gpu_power_w, 1, " W"), TEXT);
                    kv_row(c, "占用率", &fmt_u(s.gpu_util_pct, "%"), TEXT);
                    kv_row(c, "电压", &fmt_f(s.gpu_voltage_v, 2, " V"), TEXT);
                });
            });
        });
        ui.add_space(10.0);

        let clevo = &shared.clevo_extras;
        card(ui, |ui| {
            card_header(ui, "Clevo 固件能力（只读）", Some("CLEVO_GET WMI"), ACCENT);
            ui.add_space(6.0);
            let mask_txt = clevo
                .feature_mask
                .map(|m| format!("0x{m:08X}"))
                .unwrap_or_else(|| "—".into());
            kv_row(ui, "BIOS_special_feature_list", &mask_txt, TEXT);
            let gpu_sw = match clevo.gpu_switch_supported {
                Some(true) => "支持 (bit20=1)",
                Some(false) => "不支持 (bit20=0)",
                None => "—",
            };
            kv_row(
                ui,
                "GPU 切换（MSHybrid/独显）",
                gpu_sw,
                if clevo.gpu_switch_supported == Some(true) {
                    GOOD
                } else {
                    TEXT
                },
            );
            let xmp = match clevo.xmp_supported {
                Some(true) => "支持 (bit24=1)",
                Some(false) => "不支持 (bit24=0)",
                None => "—",
            };
            kv_row(
                ui,
                "内存 XMP",
                xmp,
                if clevo.xmp_supported == Some(true) {
                    GOOD
                } else {
                    TEXT
                },
            );
            if let Some(v) = clevo.gpu_switch_readonly {
                kv_row(ui, "Aero 只读值 (GetWMI 84)", &v.to_string(), TEXT);
            }
            let radio = match clevo.wireless_radio_on {
                Some(true) => "无线开启",
                Some(false) => "无线关闭",
                None => "—",
            };
            kv_row(ui, "无线状态 (CLEVO_GET)", radio, TEXT);
            let reg_radio = clevo
                .system_radio_state
                .map(|v| format!("{v}"))
                .unwrap_or_else(|| "—".into());
            kv_row(ui, "SystemRadioState 注册表", &reg_radio, TEXT);
            if !clevo.notes.is_empty() {
                ui.add_space(4.0);
                ui.separator();
                ui.add_space(4.0);
                for note in &clevo.notes {
                    ui.label(
                        egui::RichText::new(format!("· {note}"))
                            .size(11.5)
                            .color(MUTED),
                    );
                }
            }
        });
        ui.add_space(10.0);

        card(ui, |ui| {
            let cnt = format!("{} 个设备", inv.smbus_devices.len());
            card_header(ui, "I2C / SMBus 总线", Some(cnt.as_str()), ACCENT);
            ui.add_space(4.0);
            ui.label(
                egui::RichText::new("本机仅有一个 SMBus/I2C 控制器（HM370，驱动 SmbDrvI，由 Synaptics 触摸板占用）；无独立 I2C 传感器/SPD 透传接口，面板仅展示只读拓扑信息。")
                    .size(12.0)
                    .color(MUTED),
            );
            ui.add_space(6.0);
            if inv.smbus_devices.is_empty() {
                ui.label(egui::RichText::new("未发现").size(13.0).color(MUTED));
            }
            for d in &inv.smbus_devices {
                sub_card(ui, |ui| {
                    ui.horizontal(|ui| {
                        ui.label(
                            egui::RichText::new(clean_field(&d.name))
                                .size(13.0)
                                .strong()
                                .color(TEXT),
                        );
                        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                            let ok = status_ok(&d.status);
                            ui.label(
                                egui::RichText::new(clean_field(&d.status))
                                    .size(12.0)
                                    .strong()
                                    .color(if ok { GOOD } else { MUTED }),
                            );
                        });
                    });
                    ui.label(
                        egui::RichText::new(format!("设备 ID  {}", clean_field(&d.device_id)))
                            .size(12.0)
                            .color(MUTED),
                    );
                    ui.label(
                        egui::RichText::new(format!("驱动  {}", clean_field(&d.driver)))
                            .size(12.0)
                            .color(ACCENT),
                    );
                });
                ui.add_space(6.0);
            }
        });
        ui.add_space(10.0);

        card(ui, |ui| {
            let mut regs = s.ec_registers.clone();
            regs.sort_by_key(|(a, _)| *a);
            let cnt = format!("{} 项", regs.len());
            card_header(ui, "EC 寄存器（只读）", Some(cnt.as_str()), GOOD);
            ui.add_space(6.0);
            if regs.is_empty() {
                ui.label(
                    egui::RichText::new("未读取到 EC 寄存器（EC 不可用或尚未刷新）")
                        .size(13.0)
                        .color(MUTED),
                );
            } else {
                egui::Grid::new("ec_reg_grid")
                    .num_columns(4)
                    .spacing([18.0, 6.0])
                    .show(ui, |ui| {
                        ui.label(egui::RichText::new("地址").size(11.0).color(MUTED));
                        ui.label(egui::RichText::new("十六进制").size(11.0).color(MUTED));
                        ui.label(egui::RichText::new("十进制").size(11.0).color(MUTED));
                        ui.label(egui::RichText::new("说明").size(11.0).color(MUTED));
                        ui.end_row();
                        for (addr, val) in regs.iter() {
                            ui.label(
                                egui::RichText::new(format!("0x{addr:02X}"))
                                    .size(12.0)
                                    .monospace()
                                    .color(ACCENT),
                            );
                            ui.label(
                                egui::RichText::new(format!("0x{val:02X}"))
                                    .size(12.0)
                                    .monospace()
                                    .color(TEXT),
                            );
                            ui.label(
                                egui::RichText::new(format!("{val}"))
                                    .size(12.0)
                                    .monospace()
                                    .color(MUTED),
                            );
                            let note = ec_reg_note(*addr);
                            let note_col = if note == "EC RAM" { MUTED } else { TEXT };
                            ui.label(egui::RichText::new(note).size(12.0).color(note_col));
                            ui.end_row();
                        }
                    });
            }
        });
        ui.add_space(10.0);

        card(ui, |ui| {
            card_header(ui, "风扇曲线表", Some("当前表 / 已保存自定义"), WARN);
            ui.add_space(6.0);
            match &s.fan_table {
                Some(t) => fan_table_rows(ui, "当前生效表（默认）", t, ACCENT),
                None => {
                    ui.label(
                        egui::RichText::new("当前生效表：—")
                            .size(12.0)
                            .color(MUTED),
                    );
                }
            }
            ui.add_space(8.0);
            match &s.fan_custom {
                Some(t) => fan_table_rows(ui, "已保存的自定义曲线", t, PURPLE),
                None => {
                    ui.label(
                        egui::RichText::new("已保存的自定义曲线：未保存")
                            .size(12.0)
                            .color(MUTED),
                    );
                }
            }
        });
        ui.add_space(10.0);
    }

    fn page_diagnostics(
        &mut self,
        ui: &mut egui::Ui,
        ctx: &egui::Context,
        s: &EcSnapshot,
        pending: bool,
        shared: &Shared,
    ) {
        let w2 = kpi_width(ui, 4);
        ui.horizontal_wrapped(|ui| {
            kpi_tile(
                ui,
                w2,
                "EC / PawnIO",
                if s.available { "已连接" } else { "不可用" },
                "PawnIO EC RAM + CLEVO_GET WMI",
                if s.available { GOOD } else { DANGER },
            );
            kpi_tile(
                ui,
                w2,
                "管理员权限",
                if self.elevated { "已提权" } else { "未提权" },
                "UAC 自动提权启动",
                if self.elevated { GOOD } else { WARN },
            );
            let wm = match s.brightness_pct {
                Some(v) => format!("{v}%"),
                None => "—".into(),
            };
            kpi_tile(
                ui,
                w2,
                "WMI 亮度",
                &wm,
                "WmiMonitorBrightnessMethods",
                if s.brightness_pct.is_some() {
                    GOOD
                } else {
                    MUTED
                },
            );
            let bh = battery_health(s);
            let bh_txt = match bh {
                Some(h) => format!("{h:.1}%"),
                None => "—".into(),
            };
            kpi_tile(
                ui,
                w2,
                "电池健康",
                &bh_txt,
                "满充容量 / 设计容量",
                if bh.is_some() { GOOD } else { MUTED },
            );
        });
        ui.add_space(10.0);

        card(ui, |ui| {
            card_header(ui, "程序设置", Some("登录与启动"), ACCENT);
            ui.add_space(4.0);
            kv_row(
                ui,
                "开机自启动",
                if shared.autostart { "已启用" } else { "未启用" },
                if shared.autostart { GOOD } else { MUTED },
            );
            ui.add_space(4.0);
            ui.horizontal_wrapped(|ui| {
                let label = if shared.autostart {
                    "关闭开机自启"
                } else {
                    "开启开机自启"
                };
                if ui.button(label).clicked() && !pending {
                    let _ = self.tx.send(Command::SetAutostart(!shared.autostart));
                }
                ui.label(
                    egui::RichText::new("通过 Windows 任务计划（登录时触发、最高权限）后台启动，不会弹 UAC；同一时间只运行一个实例，不会多出托盘图标。")
                        .size(11.5)
                        .color(MUTED),
                );
            });
            ui.label(
                egui::RichText::new(format!(
                    "计划任务：ClevoControlCenterAutoStart · 路径：{}",
                    std::env::current_exe()
                        .map(|p| p.display().to_string())
                        .unwrap_or_else(|_| "—".into())
                ))
                .size(11.0)
                .color(MUTED),
            );
        });
        ui.add_space(10.0);

        card(ui, |ui| {
            card_header(ui, "持久化状态文件", None, ACCENT);
            ui.add_space(4.0);
            ui.label(
                egui::RichText::new(state_path())
                    .size(12.0)
                    .monospace()
                    .color(TEXT),
            );
            ui.label(
                egui::RichText::new("保存上次使用的电源模式、风扇模式 / 偏移 / 自定义曲线与键盘背光设置，启动时自动恢复。")
                    .size(11.0)
                    .color(MUTED),
            );
        });
        ui.add_space(10.0);

        let oc = &shared.overclock;
        card(ui, |ui| {
            card_header(ui, "调校接口状态", Some("只读探测结果"), PURPLE);
            ui.add_space(4.0);
            let supported = shared.gpu_limits.is_some();
            kv_row(
                ui,
                "GPU 频率偏移接口",
                if supported { "可用" } else { "不可用" },
                if supported { GOOD } else { WARN },
            );
            kv_row(ui, "当前 GPU 偏移", &fmt_offsets(shared.gpu_offsets), TEXT);
            let overlay_txt = match (shared.overlay.supported, shared.overlay.active) {
                (true, Some(m)) => format!("可用 · 当前 {}", overlay_mode_name(m)),
                (true, None) => "可用 · 当前未知".to_string(),
                (false, _) => "不支持 / 无法读取".to_string(),
            };
            kv_row(
                ui,
                "Windows 电源模式叠加层",
                &overlay_txt,
                if shared.overlay.supported { GOOD } else { MUTED },
            );
            let plan_txt = match shared.power_schemes.iter().find(|p| p.active) {
                Some(p) => p.name.clone(),
                None => "—".into(),
            };
            kv_row(ui, "Windows 活跃电源计划", &plan_txt, TEXT);
            let mut mode_keys: Vec<(u32, u32, u32)> = Vec::new();
            for m in &shared.display_modes {
                let k = (m.width, m.height, m.refresh_hz);
                if !mode_keys.contains(&k) {
                    mode_keys.push(k);
                }
            }
            let modes_txt = if mode_keys.is_empty() {
                "未枚举到".to_string()
            } else {
                format!("{} 个可选模式", mode_keys.len())
            };
            kv_row(ui, "显示模式枚举", &modes_txt, TEXT);
            let gpu_txt = match (oc.gpu_name.as_deref(), oc.gpu_driver.as_deref()) {
                (Some(n), Some(d)) => format!("{n} / 驱动 {d}"),
                (Some(n), None) => n.to_string(),
                (None, Some(d)) => format!("驱动 {d}"),
                (None, None) => "—".into(),
            };
            kv_row(ui, "NVML GPU", &gpu_txt, TEXT);
            let xtu = &shared.xtu;
            kv_row(
                ui,
                "CPU MSR 调校",
                if xtu.available { "可用" } else { "不可用" },
                if xtu.available { GOOD } else { WARN },
            );
            let pl_txt = match (xtu.pl1_w, xtu.pl2_w) {
                (Some(a), Some(b)) => format!(
                    "PL1 {:.0} W / PL2 {:.0} W（默认 {:.0} / {:.0} W）",
                    a,
                    b,
                    xtu.default_pl1_w.unwrap_or(0.0),
                    xtu.default_pl2_w.unwrap_or(0.0)
                ),
                _ => "—".into(),
            };
            kv_row(
                ui,
                "CPU 功耗墙",
                &pl_txt,
                if xtu.supports_pl { GOOD } else { MUTED },
            );
            let ratio_txt = if xtu.ratio_limits.len() == 6 {
                format!(
                    "1..6 核 {} · 默认 {}",
                    xtu.ratio_limits
                        .iter()
                        .map(|v| v.to_string())
                        .collect::<Vec<_>>()
                        .join("/"),
                    xtu.ratio_defaults
                        .iter()
                        .map(|v| v.to_string())
                        .collect::<Vec<_>>()
                        .join("/")
                )
            } else {
                "—".into()
            };
            kv_row(
                ui,
                "CPU 倍频上限",
                &ratio_txt,
                if xtu.supports_ratio { GOOD } else { MUTED },
            );
            let volt_txt = match (xtu.supports_voltage, xtu.voltage_offset_mv) {
                (true, Some(mv)) => format!("{mv:+} mV（可调）"),
                (true, None) => "可调（读回失败）".to_string(),
                (false, Some(mv)) => format!("{mv:+} mV（只读，MSR 0x150 写入被忽略）"),
                (false, None) => "不可用（MSR 0x150 写入被忽略）".to_string(),
            };
            kv_row(
                ui,
                "CPU 电压偏移",
                &volt_txt,
                if xtu.supports_voltage { GOOD } else { WARN },
            );
        });
        ui.add_space(10.0);

        card(ui, |ui| {
            card_header(ui, "无线与显示调校状态", Some("只读探测结果"), ACCENT);
            ui.add_space(4.0);
            let wifi_radio = shared.radios.iter().find(|r| r.kind == "wifi");
            let bt_radio = shared.radios.iter().find(|r| r.kind == "bluetooth");
            if let Some(r) = wifi_radio {
                kv_row(
                    ui,
                    "WiFi 无线电",
                    &format!("{} · {}", if r.on { "开" } else { "关" }, r.name),
                    if r.on { GOOD } else { MUTED },
                );
            } else {
                kv_row(
                    ui,
                    "WiFi 无线电",
                    &fmt_bool(s.wifi_on, "开（系统状态）", "关（系统状态）"),
                    MUTED,
                );
            }
            if let Some(r) = bt_radio {
                kv_row(
                    ui,
                    "蓝牙无线电",
                    &format!("{} · {}", if r.on { "开" } else { "关" }, r.name),
                    if r.on { GOOD } else { MUTED },
                );
            } else {
                kv_row(ui, "蓝牙无线电", "未读取到", MUTED);
            }
            if shared.radios.is_empty() {
                ui.label(
                    egui::RichText::new("未读取到 Windows 无线电设备（需要管理员权限）")
                        .size(11.5)
                        .color(WARN),
                );
            }
            let (ab_txt, ab_col) = match shared.adaptive_brightness {
                Some(true) => ("开", GOOD),
                Some(false) => ("关", MUTED),
                None => ("—", MUTED),
            };
            kv_row(ui, "自适应亮度", ab_txt, ab_col);
            let ac_txt = shared
                .brightness_ac_dc
                .map(|(ac, _)| format!("{ac}%"))
                .unwrap_or_else(|| "—".into());
            let dc_txt = shared
                .brightness_ac_dc
                .map(|(_, dc)| format!("{dc}%"))
                .unwrap_or_else(|| "—".into());
            kv_row(ui, "AC 亮度（接通电源）", &ac_txt, TEXT);
            kv_row(ui, "DC 亮度（电池供电）", &dc_txt, TEXT);
        });
        ui.add_space(10.0);

        card(ui, |ui| {
            card_header(
                ui,
                "音频 / Sound Blaster / 网络适配器",
                Some("只读探测结果"),
                ACCENT,
            );
            ui.add_space(4.0);
            let aud = &shared.audio;
            let aud_txt = match aud.device_name.as_deref() {
                Some(name) if aud.available => name.to_string(),
                Some(name) => format!("{name}（不可控）"),
                None => "未检测到".into(),
            };
            kv_row(
                ui,
                "默认播放设备",
                &aud_txt,
                if aud.available { GOOD } else { MUTED },
            );
            let vol_txt = match (aud.volume_pct, aud.muted) {
                (Some(v), Some(m)) => format!("{v}% · {}", if m { "已静音" } else { "未静音" }),
                (Some(v), None) => format!("{v}%"),
                (None, Some(m)) => format!("— · {}", if m { "已静音" } else { "未静音" }),
                (None, None) => "—".into(),
            };
            kv_row(ui, "默认设备音量 / 静音", &vol_txt, TEXT);
            kv_row(
                ui,
                "活动播放设备数",
                &format!("{} 个", aud.devices.len()),
                TEXT,
            );
            let sb = &shared.sb;
            kv_row(
                ui,
                "Sound Blaster Connect",
                if sb.installed { "已安装" } else { "未安装" },
                if sb.installed { GOOD } else { WARN },
            );
            let sb_on = match sb.enabled {
                Some(true) => "开",
                Some(false) => "关",
                None => "—",
            };
            kv_row(
                ui,
                "SB 主开关",
                sb_on,
                if sb.enabled == Some(true) { GOOD } else { MUTED },
            );
            kv_row(
                ui,
                "SB 当前配置",
                sb.profile.as_deref().unwrap_or("—"),
                if sb.profile.is_some() { PURPLE } else { MUTED },
            );
            let up_count = shared.net.iter().filter(|a| a.is_up).count();
            kv_row(
                ui,
                "网络适配器",
                &format!("{} 个 · 已连接 {} 个", shared.net.len(), up_count),
                if up_count > 0 {
                    GOOD
                } else if shared.net.is_empty() {
                    WARN
                } else {
                    MUTED
                },
            );
            let active_names: Vec<&str> = shared
                .net
                .iter()
                .filter(|a| a.is_up)
                .map(|a| a.name.as_str())
                .collect();
            let names_txt = if active_names.is_empty() {
                if shared.net.is_empty() {
                    "未枚举到".to_string()
                } else {
                    "无已连接网卡".to_string()
                }
            } else {
                active_names.join(" / ")
            };
            kv_block(ui, "已连接网卡", &names_txt, TEXT);
        });
        ui.add_space(10.0);

        card(ui, |ui| {
            card_header(ui, "快捷键监听（CLEVO_EVENT）", Some("用户态 WMI"), ACCENT);
            ui.add_space(4.0);
            kv_row(
                ui,
                "监听状态",
                if hotkeys::enabled() { "运行中" } else { "已暂停" },
                if hotkeys::enabled() { GOOD } else { MUTED },
            );
            let last = hotkeys::last_event().unwrap_or_else(|| "—".into());
            kv_row(ui, "最近事件", &last, TEXT);
            ui.add_space(4.0);
            ui.horizontal_wrapped(|ui| {
                let on = hotkeys::enabled();
                if ui
                    .button(if on { "暂停本程序快捷键" } else { "恢复本程序快捷键" })
                    .clicked()
                {
                    hotkeys::set_enabled(!on);
                }
                ui.label(
                    egui::RichText::new(if on {
                        "本程序正在处理 Fn 快捷键；如保留原厂 HkeyTray 建议暂停本项以避免重复触发"
                    } else {
                        "本程序暂不处理快捷键（仍记录事件码）；F1 等由原厂 Hotkey/HkeyTray 或 Windows 处理"
                    })
                    .size(11.5)
                    .color(MUTED),
                );
            });
            ui.label(
                egui::RichText::new("直接监听固件 CLEVO_EVENT WMI 事件，不依赖原厂 HotkeyService/HkeyTray 常驻程序：支持电源模式循环、风扇模式（Auto/Max/MAX-Q）、触控板开关、摄像头开关、键盘背光、显示切换等；亮度/音量/静音等标准键由 Windows 处理。")
                    .size(11.5)
                    .color(MUTED),
            );
        });
        ui.add_space(10.0);

        let fp = &shared.fingerprint;
        card(ui, |ui| {
            card_header(ui, "指纹 / Windows Hello", Some("Synaptics WBDI · WinBio"), ACCENT);
            ui.add_space(4.0);
            let present = fp.device_present;
            kv_row(
                ui,
                "指纹设备",
                if present { fp.device_name.as_deref().unwrap_or("已检测到") } else { "未检测到" },
                if present { GOOD } else { WARN },
            );
            let drv = match (fp.driver_version.as_deref(), fp.driver_date.as_deref()) {
                (Some(v), Some(d)) => format!("{v} · {d}"),
                (Some(v), None) => v.to_string(),
                _ => "—".into(),
            };
            kv_row(ui, "驱动版本", &drv, TEXT);
            kv_row(
                ui,
                "生物识别服务 (WbioSrvc)",
                if fp.service_running { "运行中" } else { "已停止" },
                if fp.service_running { GOOD } else { WARN },
            );
            let ready = match fp.sensor_ready {
                Some(true) => ("就绪", GOOD),
                Some(false) => ("未枚举到传感器", WARN),
                None => ("—", MUTED),
            };
            kv_row(ui, "传感器状态", ready.0, ready.1);
            let enrolled = match fp.enrolled {
                Some(true) => ("已录入指纹", GOOD),
                Some(false) => ("未录入指纹", WARN),
                None => ("—", MUTED),
            };
            kv_row(ui, "当前用户指纹", enrolled.0, enrolled.1);
            ui.add_space(6.0);
            ui.horizontal_wrapped(|ui| {
                if primary_button(ui, "打开登录选项（录入指纹）").clicked() {
                    let _ = fingerprint::open_sign_in_options();
                }
                if ui.button("刷新状态").clicked() && !pending {
                    let _ = self.tx.send(Command::RefreshFingerprint);
                }
                if !fp.service_running
                    && ui.button("启动生物识别服务").clicked()
                    && !pending
                {
                    let _ = self.tx.send(Command::StartBiometricService);
                }
            });
            ui.add_space(4.0);
            for note in &fp.notes {
                ui.label(egui::RichText::new(format!("· {note}")).size(11.5).color(MUTED));
            }
        });
        ui.add_space(10.0);

        card(ui, |ui| {
            card_header(ui, "诊断与支持", None, GOOD);
            ui.add_space(4.0);
            ui.horizontal_wrapped(|ui| {
                if primary_button(ui, "复制诊断信息").clicked() {
                    let report = build_report(s, self.elevated, pending, shared);
                    ctx.copy_text(report);
                    self.copied_at = Some(Instant::now());
                }
                let copied = self
                    .copied_at
                    .map(|t| t.elapsed() < Duration::from_secs(3))
                    .unwrap_or(false);
                if copied {
                    dot(ui, GOOD, 8.0);
                    ui.label(
                        egui::RichText::new("已复制到剪贴板")
                            .size(12.0)
                            .strong()
                            .color(GOOD),
                    );
                } else {
                    ui.label(
                        egui::RichText::new("生成包含版本、状态与实时读数的中文报告")
                            .size(12.0)
                            .color(MUTED),
                    );
                }
            });
            ui.add_space(4.0);
            ui.label(
                egui::RichText::new("刷新状态：快照每 2 秒自动刷新一次；点击上方按钮即可复制当前快照。")
                    .size(12.0)
                    .color(MUTED),
            );
        });
        ui.add_space(10.0);

        card(ui, |ui| {
            card_header(ui, "注意事项", None, WARN);
            ui.add_space(4.0);
            ui.label(
                egui::RichText::new("· 若系统托盘仍在运行原厂 Control Center 或热键服务，快捷键可能同时触发两边的风扇 / 电源设置，建议退出原厂常驻程序。")
                    .size(12.0)
                    .color(MUTED),
            );
            ui.label(
                egui::RichText::new("· 关闭屏幕后按任意键或移动鼠标即可恢复；键盘背光休眠由 EC 独立计时。")
                    .size(12.0)
                    .color(MUTED),
            );
            ui.label(
                egui::RichText::new("· 自定义风扇曲线与偏移写入 EC 后立即生效，重启后由 PawnIO 重新应用上次保存的设置。")
                    .size(12.0)
                    .color(MUTED),
            );
        });
        ui.add_space(10.0);
    }
}

// ---------------------------------------------------------------------------
// Diagnostics report
// ---------------------------------------------------------------------------

fn build_report(s: &EcSnapshot, elevated: bool, pending: bool, shared: &Shared) -> String {
    let mut out = String::new();
    let _ = writeln!(out, "===== Clevo Control Center 诊断报告 =====");
    let _ = writeln!(out, "版本: v0.3.1 · PawnIO + CLEVO WMI");
    let _ = writeln!(out, "管理员权限: {}", if elevated { "是" } else { "否" });
    let _ = writeln!(out, "EC / PawnIO: {}", if s.available { "已连接" } else { "不可用" });
    let _ = writeln!(out, "命令应用状态: {}", if pending { "正在应用" } else { "空闲" });
    let _ = writeln!(out, "持久化文件: {}", state_path());
    let _ = writeln!(out);
    if !shared.disks.is_empty() {
        let _ = writeln!(out, "[磁盘]");
        for d in &shared.disks {
            let temp = d
                .temperature_c
                .map(|v| format!("{v} °C"))
                .unwrap_or_else(|| "未上报".into());
            let mut line = format!(
                "{} ({}/{}) {} · 固件 {} · 健康 {} · 温度 {}",
                d.name,
                d.bus,
                d.media,
                fmt_bytes(d.size_bytes),
                clean_field(&d.firmware),
                clean_field(&d.health),
                temp
            );
            if let Some(w) = d.wear_pct {
                let _ = write!(line, " · 寿命已用 {w}%");
            }
            if let Some(h) = d.power_on_hours {
                let _ = write!(line, " · 通电 {h} 小时");
            }
            if let Some(u) = d.unsafe_shutdowns {
                let _ = write!(line, " · 异常断电 {u}");
            }
            if let Some(m) = d.media_errors {
                let _ = write!(line, " · 媒体错误 {m}");
            }
            let _ = writeln!(out, "{line}");
        }
        let idle = |v: Option<u32>| match v {
            Some(0) => "从不".to_string(),
            Some(secs) => format!("{} 分钟", (secs + 59) / 60),
            None => "—".into(),
        };
        let _ = writeln!(
            out,
            "硬盘空闲关闭（电源计划）: AC {} / DC {}",
            idle(shared.disk_idle_ac),
            idle(shared.disk_idle_dc)
        );
        let _ = writeln!(out);
    }
    let _ = writeln!(out, "[温度与风扇]");
    let _ = writeln!(out, "CPU 温度: {}", fmt_temp(s.cpu_temp_c));
    let _ = writeln!(
        out,
        "CPU 风扇: {} / 占空比 {}",
        fmt_u(s.cpu_fan_rpm, " RPM"),
        fmt_u(s.cpu_fan_duty.map(|d| d as u32), "%")
    );
    let _ = writeln!(
        out,
        "GPU 风扇: {} / 占空比 {}",
        fmt_u(s.gpu_fan_rpm, " RPM"),
        fmt_u(s.gpu_fan_duty.map(|d| d as u32), "%")
    );
    let _ = writeln!(out, "风扇模式: {}", opt_map(s.fan_mode.map(fan_mode_name)));
    let _ = writeln!(
        out,
        "风扇偏移: {}",
        fmt_u(s.fan_offset_percent.map(|v| v as u32), "%")
    );
    let _ = writeln!(out);
    let _ = writeln!(out, "[实时遥测]");
    let _ = writeln!(out, "CPU 频率: {}", fmt_f(s.cpu_freq_mhz, 0, " MHz"));
    let _ = writeln!(out, "CPU 功率: {}", fmt_f(s.cpu_power_w, 1, " W"));
    let _ = writeln!(out, "CPU 电压: {}", fmt_f(s.cpu_voltage_v, 2, " V"));
    let _ = writeln!(
        out,
        "CPU 利用率: {}",
        fmt_u(s.cpu_util_pct.map(|v| v as u32), "%")
    );
    let _ = writeln!(
        out,
        "内存使用: {}",
        fmt_u(s.mem_used_pct.map(|v| v as u32), "%")
    );
    let _ = writeln!(
        out,
        "内存总量: {}",
        match s.mem_total_mb {
            Some(mb) => format!("{:.1} GB", mb as f32 / 1024.0),
            None => "—".into(),
        }
    );
    let _ = writeln!(out, "GPU 温度: {}", fmt_u(s.gpu_temp_c, " °C"));
    let _ = writeln!(out, "GPU 核心频率: {}", fmt_u(s.gpu_freq_mhz, " MHz"));
    let _ = writeln!(out, "GPU 显存频率: {}", fmt_u(s.gpu_mem_freq_mhz, " MHz"));
    let _ = writeln!(out, "GPU 功率: {}", fmt_f(s.gpu_power_w, 1, " W"));
    let _ = writeln!(out, "GPU 占用率: {}", fmt_u(s.gpu_util_pct, "%"));
    let _ = writeln!(out, "GPU 电压: {}", fmt_f(s.gpu_voltage_v, 2, " V"));
    let _ = writeln!(out);
    let _ = writeln!(out, "[电源与电池]");
    let _ = writeln!(out, "电源模式: {}", opt_map(s.power_mode.map(power_mode_name)));
    let _ = writeln!(
        out,
        "电源来源: {}",
        match (s.ac_online, s.battery_charging) {
            (Some(true), Some(true)) => "AC · 充电中",
            (Some(true), _) => "AC 电源",
            (Some(false), _) => "电池供电",
            _ => "—",
        }
    );
    let _ = writeln!(
        out,
        "电池电量: {}",
        fmt_u(s.battery_percent.map(|v| v as u32), "%")
    );
    let _ = writeln!(
        out,
        "电池电压: {}",
        match s.battery_voltage_mv {
            Some(mv) => format!("{:.2} V", mv as f32 / 1000.0),
            None => "—".into(),
        }
    );
    let _ = writeln!(out, "电池型号: {}", opt_text(s.battery_model.as_deref()));
    let _ = writeln!(out, "电池化学: {}", opt_text(s.battery_chemistry.as_deref()));
    let _ = writeln!(
        out,
        "充电阈值: {}",
        match (
            s.charge_limit_start,
            s.charge_limit_stop,
            s.charge_limit_enabled
        ) {
            (Some(start), Some(stop), Some(enabled)) => format!(
                "{} · 起充 {start}% / 停充 {stop}%",
                if enabled { "已启用" } else { "未限制" }
            ),
            _ => "未读取（需管理员权限与 CLEVO_GET）".into(),
        }
    );
    let _ = writeln!(
        out,
        "电池健康度: {}",
        match battery_health(s) {
            Some(h) => format!("{h:.1}%"),
            None => "—".into(),
        }
    );
    let _ = writeln!(
        out,
        "循环次数: {}",
        match s.battery_cycle_count {
            Some(n) if n > 0 => format!("{n} 次"),
            _ => "未上报".into(),
        }
    );
    let _ = writeln!(out, "剩余容量: {}", fmt_u(s.battery_remaining_mwh, " mWh"));
    let _ = writeln!(out, "满充容量: {}", fmt_u(s.battery_full_mwh, " mWh"));
    let _ = writeln!(
        out,
        "设计容量: {} / {}",
        fmt_u(s.battery_design_mwh, " mWh"),
        fmt_u(s.battery_design_mah, " mAh")
    );
    if let Some(w) = s.battery_charge_rate_mw.filter(|v| *v > 0) {
        let _ = writeln!(out, "充电功率: {:.1} W", w as f32 / 1000.0);
    }
    if let Some(w) = s.battery_discharge_rate_mw.filter(|v| *v > 0) {
        let _ = writeln!(out, "放电功率: {:.1} W", w as f32 / 1000.0);
    }
    let _ = writeln!(out, "WiFi: {}", fmt_bool(s.wifi_on, "开", "关"));
    let _ = writeln!(out);
    let _ = writeln!(out, "[屏幕与设备]");
    let _ = writeln!(
        out,
        "亮度: {}",
        fmt_u(s.brightness_pct.map(|v| v as u32), "%")
    );
    let _ = writeln!(out, "触控板: {}", fmt_bool(s.touchpad_on, "开", "关"));
    let _ = writeln!(out, "摄像头: {}", fmt_bool(s.camera_on, "开", "关"));
    let _ = writeln!(
        out,
        "左 Win 键: {}",
        match s.left_win_disabled {
            Some(true) => "已禁用",
            Some(false) => "正常",
            None => "—",
        }
    );
    let _ = writeln!(
        out,
        "键盘背光亮度: {}",
        match s.kb_level {
            Some(l) => kb_level_name(l),
            None => "—",
        }
    );
    let _ = writeln!(
        out,
        "键盘灯效: {}",
        match s.kb_mode {
            Some(m) => kb_mode_name(m),
            None => "—",
        }
    );
    let _ = writeln!(
        out,
        "键盘休眠: {}",
        match s.kb_sleep_secs {
            Some(0) => "关闭".to_string(),
            Some(v) => format!("{v} 秒"),
            None => "—".to_string(),
        }
    );
    for d in &s.inventory.displays {
        let _ = writeln!(
            out,
            "显示器: {} {} / 序列号 {} / 年份 {} / {}x{} @ {} Hz",
            clean_field(&d.manufacturer),
            clean_field(&d.product),
            clean_field(&d.serial),
            match d.year {
                Some(y) => y.to_string(),
                None => "—".into(),
            },
            d.width,
            d.height,
            d.refresh_hz
        );
    }
    let _ = writeln!(out);
    let _ = writeln!(out, "[无线与显示调校状态]");
    if shared.radios.is_empty() {
        let _ = writeln!(out, "Windows 无线电设备: 未读取到（需要管理员权限）");
    } else {
        for radio in &shared.radios {
            let kind_label = match radio.kind.as_str() {
                "wifi" => "WiFi",
                "bluetooth" => "蓝牙",
                other => other,
            };
            let _ = writeln!(
                out,
                "无线电 {kind_label}: {} | 设备 {} | kind={}",
                if radio.on { "开" } else { "关" },
                radio.name,
                radio.kind
            );
        }
    }
    let _ = writeln!(
        out,
        "自适应亮度: {}",
        match shared.adaptive_brightness {
            Some(true) => "开",
            Some(false) => "关",
            None => "—",
        }
    );
    let _ = writeln!(
        out,
        "AC/DC 亮度: {}",
        match shared.brightness_ac_dc {
            Some((ac, dc)) => format!("AC {ac}% / DC {dc}%"),
            None => "—".into(),
        }
    );
    let _ = writeln!(out);
    let aud = &shared.audio;
    let _ = writeln!(out, "[音频]");
    let _ = writeln!(
        out,
        "Core Audio 可用: {}",
        if aud.available { "是" } else { "否" }
    );
    let _ = writeln!(
        out,
        "默认播放设备: {}",
        aud.device_name.as_deref().unwrap_or("—")
    );
    let _ = writeln!(
        out,
        "音量: {} / 静音: {} / 声道: {}",
        aud.volume_pct
            .map(|v| format!("{v}%"))
            .unwrap_or_else(|| "—".into()),
        match aud.muted {
            Some(true) => "是",
            Some(false) => "否",
            None => "—",
        },
        aud.channels
            .map(|c| format!("{c}"))
            .unwrap_or_else(|| "—".into())
    );
    for d in &aud.devices {
        let _ = writeln!(
            out,
            "活动播放设备: {}{}",
            d.name,
            if d.is_default { "（默认）" } else { "" }
        );
    }
    for note in &aud.notes {
        let _ = writeln!(out, "  - {note}");
    }
    let sb = &shared.sb;
    let _ = writeln!(out);
    let _ = writeln!(out, "[Sound Blaster Connect]");
    let _ = writeln!(out, "已安装: {}", if sb.installed { "是" } else { "否" });
    let _ = writeln!(out, "应用运行: {}", if sb.app_running { "是" } else { "否" });
    let _ = writeln!(out, "服务运行: {}", if sb.service_running { "是" } else { "否" });
    let _ = writeln!(
        out,
        "主开关: {}",
        match sb.enabled {
            Some(true) => "开",
            Some(false) => "关",
            None => "—",
        }
    );
    let _ = writeln!(
        out,
        "当前配置: {} / 可用配置: {}",
        sb.profile.as_deref().unwrap_or("—"),
        if sb.profiles.is_empty() {
            "—".to_string()
        } else {
            sb.profiles.join(" / ")
        }
    );
    let _ = writeln!(
        out,
        "活动设备: {}",
        sb.active_device.as_deref().unwrap_or("—")
    );
    for note in &sb.notes {
        let _ = writeln!(out, "  - {note}");
    }
    let _ = writeln!(out);
    let _ = writeln!(out, "[网络适配器]");
    let _ = writeln!(
        out,
        "适配器数量: {}（已连接 {}）",
        shared.net.len(),
        shared.net.iter().filter(|a| a.is_up).count()
    );
    for a in &shared.net {
        let _ = writeln!(
            out,
            "网卡: {} | {} | {} | 管理={} | 速率={} | MAC={} | IPv4={} | IPv6={} | 网关={} | DNS={} | DHCP={}{}{}",
            a.name,
            a.status,
            if a.is_up { "已连接" } else { "未连接" },
            if a.admin_up { "启用" } else { "禁用" },
            if a.link_speed.trim().is_empty() {
                "—"
            } else {
                a.link_speed.as_str()
            },
            if a.mac.trim().is_empty() {
                "—"
            } else {
                a.mac.as_str()
            },
            if a.ipv4.is_empty() {
                "—".to_string()
            } else {
                a.ipv4.join(",")
            },
            if a.ipv6.is_empty() {
                "—".to_string()
            } else {
                a.ipv6.join(",")
            },
            if a.gateways.is_empty() {
                "—".to_string()
            } else {
                a.gateways.join(",")
            },
            if a.dns.is_empty() {
                "—".to_string()
            } else {
                a.dns.join(",")
            },
            if a.dhcp { "是" } else { "否" },
            if a.wireless {
                format!(
                    " | 无线 SSID={} 信号={}",
                    a.ssid.as_deref().unwrap_or("—"),
                    a.signal_pct
                        .map(|p| format!("{p}%"))
                        .unwrap_or_else(|| "—".into())
                )
            } else {
                String::new()
            },
            if a.rx_bytes.is_some() || a.tx_bytes.is_some() {
                format!(
                    " | 流量 接收={} 发送={}",
                    a.rx_bytes
                        .map(fmt_bytes)
                        .unwrap_or_else(|| "—".into()),
                    a.tx_bytes
                        .map(fmt_bytes)
                        .unwrap_or_else(|| "—".into())
                )
            } else {
                String::new()
            }
        );
    }
    let _ = writeln!(out);
    let _ = writeln!(out, "[蓝牙设备]");
    if shared.bluetooth.is_empty() {
        let _ = writeln!(out, "未读取到已配对蓝牙设备");
    }
    for d in &shared.bluetooth {
        let _ = writeln!(out, "蓝牙: {} | 地址 {} | {}", d.name, d.address, if d.connected { "已连接" } else { "已配对" });
    }
    let tp = &shared.touchpad;
    let _ = writeln!(out);
    let _ = writeln!(out, "[触控板 Precision Touchpad]");
    let _ = writeln!(out, "可用: {} | 设备: {}", if tp.available { "是" } else { "否" }, clean_field(&tp.device_name));
    let _ = writeln!(out, "驱动: {} {} / {}", clean_field(&tp.driver_provider), clean_field(&tp.driver_version), clean_field(&tp.driver_date));
    let _ = writeln!(out, "PTP: 支持={} 启用={:?} | HID Usage=0x{:02X}/0x{:02X} | 最大 {} 指", if tp.ptp_supported { "是" } else { "否" }, tp.ptp_enabled, tp.hid_usage_page.unwrap_or(0), tp.hid_usage.unwrap_or(0), tp.max_contacts.unwrap_or(0));
    if let Some(fw) = tp.firmware_version { let _ = writeln!(out, "固件: {fw}"); }
    if let Some(sn) = tp.serial_number.as_deref() { let _ = writeln!(out, "序列号: {sn}"); }
    for st in &tp.ptp_settings {
        let _ = writeln!(out, "PTP 设置: {} = {} ({})", st.key, st.value, if st.writable { "可写" } else { "只读" });
    }
    let fp = &shared.fingerprint;
    let _ = writeln!(out);
    let _ = writeln!(out, "[指纹 / Windows Hello]");
    let _ = writeln!(out, "设备: {}", if fp.device_present { fp.device_name.as_deref().unwrap_or("已检测到") } else { "未检测到" });
    let _ = writeln!(out, "驱动: {} / {}", fp.driver_version.as_deref().unwrap_or("-"), fp.driver_date.as_deref().unwrap_or("-"));
    let _ = writeln!(out, "WbioSrvc: {}", if fp.service_running { "运行中" } else { "已停止" });
    let _ = writeln!(out, "传感器就绪: {:?} / 已录入: {:?}", fp.sensor_ready, fp.enrolled);
    for n in &fp.notes { let _ = writeln!(out, "  · {n}"); }
    let _ = writeln!(out);
    let _ = writeln!(out, "[硬件摘要]");
    let _ = writeln!(out, "处理器: {}", clean_field(&s.inventory.cpu_name));
    let _ = writeln!(
        out,
        "核心/线程: {} 核 / {} 线程",
        s.inventory.cpu_cores, s.inventory.cpu_threads
    );
    let _ = writeln!(
        out,
        "主板: {} {}",
        clean_field(&s.inventory.board_manufacturer),
        clean_field(&s.inventory.board_product)
    );
    let _ = writeln!(out, "BIOS: {}", clean_field(&s.inventory.bios_version));
    for m in &s.inventory.memory {
        let _ = writeln!(
            out,
            "内存: {} | {} {} | {} GB | {} MT/s (运行 {} MT/s, 电压 {} mV)",
            clean_field(&m.locator),
            clean_field(&m.manufacturer),
            clean_field(&m.part_number),
            m.capacity_gb,
            m.speed_mts,
            m.configured_mts,
            m.configured_voltage_mv
        );
    }
    for g in &s.inventory.gpus {
        let _ = writeln!(
            out,
            "显卡: {} | 驱动 {}",
            clean_field(&g.name),
            clean_field(&g.driver_version)
        );
    }
    for d in &s.inventory.smbus_devices {
        let _ = writeln!(
            out,
            "SMBus: {} | {} | {} | {}",
            clean_field(&d.name),
            clean_field(&d.device_id),
            clean_field(&d.driver),
            clean_field(&d.status)
        );
    }
    let _ = writeln!(out);
    let _ = writeln!(out, "[风扇曲线表]");
    match &s.fan_table {
        Some(t) => {
            let _ = writeln!(out, "当前表 CPU: {}", fmt_curve(&t.cpu));
            let _ = writeln!(out, "当前表 GPU: {}", fmt_curve(&t.gpu));
        }
        None => {
            let _ = writeln!(out, "当前表: —");
        }
    }
    match &s.fan_custom {
        Some(t) => {
            let _ = writeln!(out, "自定义 CPU: {}", fmt_curve(&t.cpu));
            let _ = writeln!(out, "自定义 GPU: {}", fmt_curve(&t.gpu));
        }
        None => {
            let _ = writeln!(out, "自定义曲线: 未保存");
        }
    }
    let oc = &shared.overclock;
    let _ = writeln!(out);
    let _ = writeln!(out, "[GPU 超频与调校接口]");
    let _ = writeln!(
        out,
        "NVML GPU: {} / 驱动 {}",
        oc.gpu_name.as_deref().unwrap_or("—"),
        oc.gpu_driver.as_deref().unwrap_or("—")
    );
    let _ = writeln!(
        out,
        "频率偏移接口: {}",
        if shared.gpu_limits.is_some() {
            "可用"
        } else {
            "不可用"
        }
    );
    let _ = writeln!(
        out,
        "NVML 偏移范围: {}",
        match shared.gpu_limits {
            Some(((c_lo, c_hi), (m_lo, m_hi))) => {
                format!("核心 {c_lo:+}..{c_hi:+} MHz / 显存 {m_lo:+}..{m_hi:+} MHz")
            }
            None => "—".into(),
        }
    );
    let _ = writeln!(out, "当前已应用偏移: {}", fmt_offsets(shared.gpu_offsets));
    let _ = writeln!(
        out,
        "CPU 超频支持: {}",
        if oc.cpu_oc_supported { "是" } else { "否" }
    );
    let _ = writeln!(
        out,
        "GPU 锁频支持: {}",
        if oc.gpu_lock_supported { "是" } else { "否" }
    );
    let _ = writeln!(
        out,
        "GPU 功耗限制支持: {}",
        if oc.gpu_power_limit_supported { "是" } else { "否" }
    );
    if oc.gpu_power_limit_w.is_some() || oc.gpu_default_power_limit_w.is_some() {
        let _ = writeln!(
            out,
            "GPU 功耗限制: 当前 {} / 默认 {}",
            oc.gpu_power_limit_w
                .map(|w| format!("{w} W"))
                .unwrap_or_else(|| "—".into()),
            oc.gpu_default_power_limit_w
                .map(|w| format!("{w} W"))
                .unwrap_or_else(|| "—".into())
        );
    }
    for note in &oc.notes {
        let _ = writeln!(out, "  - {note}");
    }
    let xtu = &shared.xtu;
    let _ = writeln!(out);
    let _ = writeln!(out, "[CPU 调校（MSR / XTU 风格）]");
    let _ = writeln!(
        out,
        "CPU: {} / XTU3SERVICE: {}",
        xtu.cpu_name.as_deref().unwrap_or("—"),
        if xtu.service_running {
            "运行中"
        } else {
            "未运行"
        }
    );
    let _ = writeln!(
        out,
        "MSR 调校可用: {}",
        if xtu.available { "是" } else { "否" }
    );
    let _ = writeln!(
        out,
        "功耗墙支持: {} / 当前 PL1 {} / PL2 {} / 默认 PL1 {} / PL2 {}",
        if xtu.supports_pl { "是" } else { "否" },
        xtu.pl1_w
            .map(|v| format!("{v:.0} W"))
            .unwrap_or_else(|| "—".into()),
        xtu.pl2_w
            .map(|v| format!("{v:.0} W"))
            .unwrap_or_else(|| "—".into()),
        xtu.default_pl1_w
            .map(|v| format!("{v:.0} W"))
            .unwrap_or_else(|| "—".into()),
        xtu.default_pl2_w
            .map(|v| format!("{v:.0} W"))
            .unwrap_or_else(|| "—".into())
    );
    let ratio_fmt = |v: &Vec<u8>| {
        if v.len() == 6 {
            v.iter()
                .map(|x| x.to_string())
                .collect::<Vec<_>>()
                .join("/")
        } else {
            "—".to_string()
        }
    };
    let _ = writeln!(
        out,
        "倍频上限支持: {} / 1..6 核当前 {} / 默认 {} / 范围 {}",
        if xtu.supports_ratio { "是" } else { "否" },
        ratio_fmt(&xtu.ratio_limits),
        ratio_fmt(&xtu.ratio_defaults),
        match (xtu.ratio_min, xtu.ratio_max) {
            (Some(a), Some(b)) => format!("{a}..={b}"),
            _ => "—".to_string(),
        }
    );
    let _ = writeln!(
        out,
        "电压偏移支持: {} / 当前 {} / 允许范围 {}~{} mV",
        if xtu.supports_voltage { "是" } else { "否" },
        xtu.voltage_offset_mv
            .map(|mv| format!("{mv:+} mV"))
            .unwrap_or_else(|| "—".into()),
        xtu.voltage_offset_min_mv
            .map(|v| v.to_string())
            .unwrap_or_else(|| "—".into()),
        xtu.voltage_offset_max_mv
            .map(|v| v.to_string())
            .unwrap_or_else(|| "—".into())
    );
    for note in &xtu.notes {
        let _ = writeln!(out, "  - {note}");
    }
    let _ = writeln!(out);
    let _ = writeln!(out, "[Windows 电源模式 / 电源计划]");
    let _ = writeln!(
        out,
        "电源模式叠加层: {}",
        match (shared.overlay.supported, shared.overlay.active) {
            (true, Some(m)) => format!("可用 / 当前 {}", overlay_mode_name(m)),
            (true, None) => "可用 / 当前未知".to_string(),
            (false, _) => "不支持或无法读取".to_string(),
        }
    );
    let _ = writeln!(
        out,
        "活跃电源计划: {}",
        shared
            .power_schemes
            .iter()
            .find(|p| p.active)
            .map(|p| format!("{} ({})", p.name, p.id))
            .unwrap_or_else(|| "—".into())
    );
    for p in &shared.power_schemes {
        let _ = writeln!(
            out,
            "电源计划: {} | {} | {}",
            p.name,
            p.id,
            if p.active { "当前" } else { "" }
        );
    }
    let _ = writeln!(out, "显示模式枚举: {} 项", shared.display_modes.len());
    if let Some((w, h, hz)) = shared
        .display_modes
        .iter()
        .find(|m| m.current)
        .map(|m| (m.width, m.height, m.refresh_hz))
    {
        let _ = writeln!(out, "当前显示模式: {w}x{h} @ {hz} Hz");
    }
    let _ = writeln!(out);
    let _ = writeln!(out, "[Clevo 固件能力（只读）]");
    let _ = writeln!(
        out,
        "BIOS_special_feature_list: {}",
        shared
            .clevo_extras
            .feature_mask
            .map(|m| format!("0x{m:08X}"))
            .unwrap_or_else(|| "—".into())
    );
    let _ = writeln!(
        out,
        "GPU 切换支持: {}",
        match shared.clevo_extras.gpu_switch_supported {
            Some(true) => "是",
            Some(false) => "否",
            None => "—",
        }
    );
    let _ = writeln!(
        out,
        "内存 XMP 支持: {}",
        match shared.clevo_extras.xmp_supported {
            Some(true) => "是",
            Some(false) => "否",
            None => "—",
        }
    );
    let _ = writeln!(
        out,
        "无线状态: {} / SystemRadioState: {}",
        match shared.clevo_extras.wireless_radio_on {
            Some(true) => "开启",
            Some(false) => "关闭",
            None => "—",
        },
        shared
            .clevo_extras
            .system_radio_state
            .map(|v| v.to_string())
            .unwrap_or_else(|| "—".into())
    );
    for note in &shared.clevo_extras.notes {
        let _ = writeln!(out, "  - {note}");
    }
    if !s.ec_registers.is_empty() {
        let _ = writeln!(out);
        let _ = writeln!(out, "[EC 寄存器]");
        let mut regs = s.ec_registers.clone();
        regs.sort_by_key(|(a, _)| *a);
        for (addr, val) in regs {
            let _ = writeln!(
                out,
                "0x{:02X} = 0x{:02X} ({}) {}",
                addr,
                val,
                val,
                ec_reg_note(addr)
            );
        }
    }
    out
}

impl eframe::App for App {
    fn update(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        let view = { lock_shared(&self.shared).clone() };
        let snapshot = view.snapshot.clone();
        let pending = view.pending;
        let message = view.message.clone();
        let error = view.error;

        if ctx.input(|i| i.viewport().close_requested()) {
            if !tray::exit_requested() {
                ctx.send_viewport_cmd(egui::ViewportCommand::CancelClose);
                ctx.send_viewport_cmd(egui::ViewportCommand::Visible(false));
            } else {
                tray::stop();
            }
        }
        tray::set_modes(
            snapshot.power_mode.map(|m| m.code()),
            snapshot.fan_mode.map(|m| m.code()),
        );

        if !self.audio_dirty && !pending {
            if let Some(pct) = view.audio.volume_pct {
                self.audio_volume = pct as f32;
            }
        }
        if !self.kb_dirty {
            if let (Some(l), Some(m), Some(r)) =
                (snapshot.kb_left, snapshot.kb_mid, snapshot.kb_right)
            {
                self.kb_left = l;
                self.kb_mid = m;
                self.kb_right = r;
            }
        }
        if !self.brightness_dirty && !pending {
            if let Some(pct) = snapshot.brightness_pct {
                self.brightness = pct as f32;
            }
        }
        if !self.acdc_dirty && !pending {
            if let Some((ac, dc)) = view.brightness_ac_dc {
                self.ac_brightness = ac as f32;
                self.dc_brightness = dc as f32;
            }
        }
        if !self.charge_dirty && !pending {
            if let (Some(start), Some(stop)) = (
                snapshot.charge_limit_start,
                snapshot.charge_limit_stop,
            ) {
                self.charge_start = start;
                self.charge_stop = stop;
            }
        }
        if !self.cpu_dirty && !pending && view.xtu.available {
            if let Some(v) = view.xtu.pl1_w {
                self.cpu_pl1 = v;
            }
            if let Some(v) = view.xtu.pl2_w {
                self.cpu_pl2 = v;
            }
            if let Some(v) = view.xtu.voltage_offset_mv {
                self.cpu_voltage = v as f32;
            }
            if view.xtu.ratio_limits.len() == 6 {
                for i in 0..6 {
                    self.cpu_ratios[i] = view.xtu.ratio_limits[i];
                }
            }
        }
        if !self.gpu_power_dirty && !pending {
            if let Some(w) = view.gpu_power.override_watts {
                self.gpu_power_watts = w;
            }
        }
        if !self.gpu_dirty && !pending {
            if let Some((core, mem)) = view.gpu_offsets {
                let (core_min, core_max, mem_min, mem_max) = gpu_offset_ranges(view.gpu_limits);
                self.gpu_core = (core as f32).clamp(core_min as f32, core_max as f32);
                self.gpu_mem = (mem as f32).clamp(mem_min as f32, mem_max as f32);
            }
        }
        if !self.fan_loaded {
            if let Some(table) = snapshot.fan_custom.or(snapshot.fan_table) {
                self.fan_cpu = table.cpu.points;
                self.fan_gpu = table.gpu.points;
                self.fan_loaded = true;
            }
        }
        if snapshot.fan_mode != Some(EcFanMode::Custom) {
            if let Some(table) = snapshot.fan_table {
                self.fan_defaults = Some((table.cpu.points, table.gpu.points));
            }
        }
        if self.history.last.elapsed() >= Duration::from_millis(HISTORY_INTERVAL_MS) {
            self.history.last = Instant::now();
            push_hist(
                &mut self.history.cpu_temp,
                snapshot.cpu_temp_c.map(|v| v as f32),
            );
            push_hist(
                &mut self.history.gpu_temp,
                snapshot.gpu_temp_c.map(|v| v as f32),
            );
            push_hist(
                &mut self.history.cpu_fan,
                snapshot.cpu_fan_rpm.map(|v| v as f32),
            );
            push_hist(
                &mut self.history.gpu_fan,
                snapshot.gpu_fan_rpm.map(|v| v as f32),
            );
        }

        let tx = self.tx.clone();
        let side_frame = egui::Frame::NONE
            .fill(SIDEBAR)
            .stroke(egui::Stroke::new(1.0_f32, egui::Color32::from_rgb(18, 32, 52)))
            .inner_margin(egui::Margin::same(14));
        egui::SidePanel::left("clevo_sidebar")
            .resizable(false)
            .exact_width(206.0)
            .frame(side_frame)
            .show_separator_line(false)
            .show(ctx, |ui| {
                self.sidebar(ui, &snapshot);
            });

        let panel = egui::Frame::central_panel(&ctx.style())
            .fill(BG)
            .inner_margin(egui::Margin::same(22));
        egui::CentralPanel::default().frame(panel).show(ctx, |ui| {
            // Subtle tech grid + ambient glow behind the page content.
            let bg = ui.max_rect();
            let painter = ui.painter().clone();
            painter.rect_filled(bg, egui::CornerRadius::same(0), BG);
            let grid_col = egui::Color32::from_rgba_unmultiplied(70, 130, 200, 8);
            let step = 44.0;
            let mut x = bg.left();
            while x < bg.right() {
                painter.line_segment(
                    [
                        egui::pos2(x, bg.top()),
                        egui::pos2(x, bg.bottom()),
                    ],
                    egui::Stroke::new(1.0_f32, grid_col),
                );
                x += step;
            }
            let mut y = bg.top();
            while y < bg.bottom() {
                painter.line_segment(
                    [
                        egui::pos2(bg.left(), y),
                        egui::pos2(bg.right(), y),
                    ],
                    egui::Stroke::new(1.0_f32, grid_col),
                );
                y += step;
            }
            let glow_center = egui::pos2(bg.right() + 30.0, bg.top() - 40.0);
            for (radius, alpha) in [(360.0_f32, 3u8), (300.0, 4), (240.0, 5), (180.0, 6), (110.0, 8)] {
                painter.circle_filled(
                    glow_center,
                    radius,
                    egui::Color32::from_rgba_unmultiplied(30, 130, 220, alpha),
                );
            }
            let glow_center2 = egui::pos2(bg.left() - 40.0, bg.bottom() + 20.0);
            for (radius, alpha) in [(300.0_f32, 2u8), (220.0, 3), (150.0, 4), (90.0, 5)] {
                painter.circle_filled(
                    glow_center2,
                    radius,
                    egui::Color32::from_rgba_unmultiplied(120, 70, 230, alpha),
                );
            }

            ui.horizontal(|ui| {
                let (bar, _) =
                    ui.allocate_exact_size(egui::vec2(4.0, 42.0), egui::Sense::hover());
                let p = ui.painter();
                p.rect_filled(
                    bar.expand(2.0),
                    egui::CornerRadius::same(4),
                    egui::Color32::from_rgba_unmultiplied(56, 189, 248, 32),
                );
                p.rect_filled(bar, egui::CornerRadius::same(3), ACCENT);
                ui.add_space(2.0);
                ui.vertical(|ui| {
                    ui.label(
                        egui::RichText::new(self.page.title())
                            .size(25.0)
                            .strong()
                            .color(TEXT),
                    );
                    ui.label(
                        egui::RichText::new(self.page.subtitle())
                            .size(12.0)
                            .color(MUTED),
                    );
                });
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    if pending {
                        egui::Frame::NONE
                            .fill(CARD_SOFT)
                            .stroke(egui::Stroke::new(1.0_f32, STROKE))
                            .corner_radius(9)
                            .inner_margin(egui::Margin::symmetric(12, 5))
                            .show(ui, |ui| {
                                ui.horizontal(|ui| {
                                    ui.spinner();
                                    ui.label(
                                        egui::RichText::new("正在应用…")
                                            .size(12.0)
                                            .color(MUTED),
                                    );
                                });
                            });
                    } else if let Some(m) = &message {
                        let color = if error { WARN } else { GOOD };
                        let [r, g, b, _] = color.to_array();
                        egui::Frame::NONE
                            .fill(egui::Color32::from_rgba_unmultiplied(r, g, b, 22))
                            .stroke(egui::Stroke::new(
                                1.0_f32,
                                egui::Color32::from_rgba_unmultiplied(r, g, b, 130),
                            ))
                            .corner_radius(9)
                            .inner_margin(egui::Margin::symmetric(12, 5))
                            .show(ui, |ui| {
                                ui.horizontal(|ui| {
                                    dot(ui, color, 8.0);
                                    ui.label(
                                        egui::RichText::new(m)
                                            .size(12.0)
                                            .strong()
                                            .color(color),
                                    );
                                });
                            });
                    } else {
                        let (txt, col) = if snapshot.available {
                            ("EC 在线", GOOD)
                        } else {
                            ("EC 离线", WARN)
                        };
                        egui::Frame::NONE
                            .fill(CARD_SOFT)
                            .stroke(egui::Stroke::new(1.0_f32, STROKE))
                            .corner_radius(9)
                            .inner_margin(egui::Margin::symmetric(12, 5))
                            .show(ui, |ui| {
                                ui.horizontal(|ui| {
                                    dot(ui, col, 8.0);
                                    ui.label(
                                        egui::RichText::new(txt)
                                            .size(12.0)
                                            .strong()
                                            .color(col),
                                    );
                                });
                            });
                    }
                });
            });
            ui.add_space(8.0);
            let (sep_rect, _) = ui.allocate_exact_size(
                egui::vec2(ui.available_width(), 2.0),
                egui::Sense::hover(),
            );
            ui.painter().rect_filled(
                sep_rect,
                egui::CornerRadius::same(0),
                STROKE,
            );
            let aw = (sep_rect.width() * 0.16).clamp(70.0, 180.0);
            ui.painter().rect_filled(
                egui::Rect::from_min_size(sep_rect.min, egui::vec2(aw, 2.0)),
                egui::CornerRadius::same(1),
                ACCENT,
            );
            ui.painter().rect_filled(
                egui::Rect::from_min_size(
                    egui::pos2(sep_rect.left() + aw * 0.15, sep_rect.top()),
                    egui::vec2(aw * 0.35, 2.0),
                ),
                egui::CornerRadius::same(1),
                egui::Color32::from_rgba_unmultiplied(255, 255, 255, 140),
            );
            ui.add_space(12.0);

            let content_width = (ui.available_width() - 14.0).max(240.0);
            egui::ScrollArea::vertical()
                .auto_shrink([false, false])
                .show(ui, |ui| {
                    ui.set_min_width(content_width);
                    ui.set_max_width(content_width);
                    if !snapshot.available {
                        egui::Frame::group(ui.style())
                            .fill(egui::Color32::from_rgb(48, 36, 22))
                            .stroke(egui::Stroke::new(1.0_f32, WARN))
                            .corner_radius(10)
                            .inner_margin(egui::Margin::same(12))
                            .show(ui, |ui| {
                                ui.set_width(ui.available_width());
                                ui.label(
                                    egui::RichText::new("EC 不可用：需要 PawnIO 驱动和管理员权限，部分控制与遥测可能无法读取。")
                                        .size(13.0)
                                        .color(WARN),
                                );
                            });
                        ui.add_space(10.0);
                    }
                    match self.page {
                        Page::Overview => self.page_overview(ui, &snapshot, &view),
                        Page::Power => self.page_power(ui, &snapshot, pending, &tx, &view),
                        Page::Tuning => self.page_tuning(ui, pending, &tx, &view),
                        Page::Gpu => self.page_gpu(ui, pending, &tx, &view),
                        Page::Cooling => self.page_cooling(ui, &snapshot, pending, &tx),
                        Page::Keyboard => self.page_keyboard(ui, &snapshot, pending, &tx),
                        Page::Display => self.page_display(ui, &snapshot, pending, &tx, &view),
                        Page::Audio => self.page_audio(ui, pending, &tx, &view),
                        Page::Network => Self::page_network(ui, &snapshot, pending, &tx, &view),
                        Page::Hardware => {
                            Self::page_hardware(ui, &snapshot, pending, &tx, &view)
                        }
                        Page::Diagnostics => {
                            self.page_diagnostics(ui, ctx, &snapshot, pending, &view)
                        }
                    }
                    ui.add_space(8.0);
                });
        });
        ctx.request_repaint_after(Duration::from_millis(250));
    }
}

use windows::core::{w, PCWSTR};
use windows::Win32::Foundation::{CloseHandle, GetLastError, ERROR_ALREADY_EXISTS, HANDLE};
use windows::Win32::Security::{GetTokenInformation, TokenElevation, TOKEN_ELEVATION, TOKEN_QUERY};
use windows::Win32::System::Threading::{CreateMutexW, GetCurrentProcess, OpenProcessToken};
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

/// Held for the lifetime of the process; Windows releases the named mutex on exit.
struct SingleInstanceGuard(HANDLE);

impl Drop for SingleInstanceGuard {
    fn drop(&mut self) {
        if !self.0.0.is_null() {
            unsafe {
                let _ = CloseHandle(self.0);
            }
        }
    }
}

/// Returns None when another Clevo Control Center instance already owns the
/// per-session mutex, so a second launch does not create another tray icon.
fn acquire_single_instance() -> Option<SingleInstanceGuard> {
    unsafe {
        match CreateMutexW(None, false, w!("Local\\ClevoControlCenterSingleInstance")) {
            Ok(handle) => {
                if GetLastError() == ERROR_ALREADY_EXISTS {
                    let _ = CloseHandle(handle);
                    None
                } else {
                    Some(SingleInstanceGuard(handle))
                }
            }
            Err(_) => Some(SingleInstanceGuard(HANDLE::default())),
        }
    }
}

fn main() -> eframe::Result<()> {
    if !is_elevated() {
        relaunch_elevated();
        return Ok(());
    }
    let Some(_instance_guard) = acquire_single_instance() else {
        tray::show_main_window();
        return Ok(());
    };
    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_inner_size([1060.0, 780.0])
            .with_min_inner_size([880.0, 640.0])
            .with_title("Clevo Control Center"),
        ..Default::default()
    };
    eframe::run_native(
        "Clevo Control Center",
        options,
        Box::new(|cc| Ok(Box::new(App::new(cc)))),
    )
}
