//! Shared Clevo EC types.

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EcPowerMode {
    Quiet,
    PowerSaving,
    Performance,
    Entertainment,
}

impl EcPowerMode {
    pub fn code(self) -> u8 {
        match self {
            Self::Quiet => 0,
            Self::PowerSaving => 1,
            Self::Performance => 2,
            Self::Entertainment => 3,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EcFanMode {
    Auto,
    Max,
    Silent,
    MaxQ,
    Custom,
}

impl EcFanMode {
    pub fn code(self) -> u8 {
        match self {
            Self::Auto => 0,
            Self::Max => 1,
            Self::Silent => 3,
            Self::MaxQ => 5,
            Self::Custom => 6,
        }
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct FanPoint {
    pub temp: u8,
    pub duty: u8,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct FanCurve {
    pub points: [FanPoint; 4],
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct FanTable {
    pub cpu: FanCurve,
    pub gpu: FanCurve,
    pub fan_count: u8,
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct EcSnapshot {
    pub available: bool,
    pub cpu_temp_c: Option<u8>,
    pub secondary_temp_c: Option<u8>,
    pub cpu_fan_rpm: Option<u32>,
    pub gpu_fan_rpm: Option<u32>,
    pub cpu_fan_duty: Option<u8>,
    pub gpu_fan_duty: Option<u8>,
    pub fan_mode_byte: Option<u8>,
    pub battery_model: Option<String>,
    pub battery_chemistry: Option<String>,
    pub kb_brightness: Option<u32>,
    pub power_mode: Option<EcPowerMode>,
    pub fan_mode: Option<EcFanMode>,
    pub fan_offset_percent: Option<u8>,
    pub battery_percent: Option<u8>,
    pub battery_voltage_mv: Option<u16>,
    pub ac_online: Option<bool>,
    pub battery_charging: Option<bool>,
    pub cpu_freq_mhz: Option<f32>,
    pub cpu_power_w: Option<f32>,
    pub cpu_voltage_v: Option<f32>,
    pub gpu_temp_c: Option<u32>,
    pub gpu_freq_mhz: Option<u32>,
    pub gpu_mem_freq_mhz: Option<u32>,
    pub gpu_power_w: Option<f32>,
    pub gpu_util_pct: Option<u32>,
    pub gpu_voltage_v: Option<f32>,
    // EC fan table (active/default) and saved custom curve.
    pub fan_table: Option<FanTable>,
    pub fan_custom: Option<FanTable>,
    // Basic hardware switches.
    pub brightness_pct: Option<u8>,
    pub touchpad_on: Option<bool>,
    pub camera_on: Option<bool>,
    pub left_win_disabled: Option<bool>,
    pub wifi_on: Option<bool>,
    // Three-zone RGB keyboard state.
    pub kb_level: Option<u8>,
    pub kb_mode: Option<u8>,
    pub kb_left: Option<[u8; 3]>,
    pub kb_mid: Option<[u8; 3]>,
    pub kb_right: Option<[u8; 3]>,
    pub kb_sleep_secs: Option<u32>,
}
