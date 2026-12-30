//! Shared Clevo EC types and hardware inventory snapshots.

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

/// One SO-DIMM / DIMM module from SMBIOS (via WMI Win32_PhysicalMemory).
#[derive(Debug, Clone, Default, PartialEq)]
pub struct MemoryModule {
    pub locator: String,
    pub manufacturer: String,
    pub part_number: String,
    pub capacity_gb: u32,
    pub speed_mts: u32,
    pub configured_mts: u32,
    pub configured_voltage_mv: u32,
}

/// One display adapter from WMI Win32_VideoController.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct GpuDevice {
    pub name: String,
    pub driver_version: String,
}

/// One monitor from root\\wmi WmiMonitorID plus current mode.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct DisplayDevice {
    pub manufacturer: String,
    pub product: String,
    pub serial: String,
    pub year: Option<u32>,
    pub width: u32,
    pub height: u32,
    pub refresh_hz: u32,
}

/// One physical disk (NVMe / SATA HDD / SSD) with SMART / health details.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct DiskInfo {
    pub index: u32,
    pub name: String,
    pub bus: String,
    pub media: String,
    pub size_bytes: u64,
    pub firmware: String,
    pub health: String,
    pub temperature_c: Option<u16>,
    pub critical_warning: Option<u8>,
    pub available_spare_pct: Option<u8>,
    pub wear_pct: Option<u16>,
    pub power_on_hours: Option<u64>,
    pub power_cycles: Option<u64>,
    pub unsafe_shutdowns: Option<u64>,
    pub media_errors: Option<u64>,
    pub read_errors: Option<u64>,
    pub write_errors: Option<u64>,
    pub start_stop_cycles: Option<u64>,
    pub load_unload_cycles: Option<u64>,
    pub data_read_bytes: Option<u64>,
    pub data_written_bytes: Option<u64>,
}

/// One PnP device relevant to the hardware / I2C topology.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct BusDevice {
    pub name: String,
    pub device_id: String,
    pub driver: String,
    pub status: String,
}

/// Inventory collected once by WMI: CPU, GPU, memory, display, SMBus/I2C devices.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct HardwareInventory {
    pub cpu_name: String,
    pub cpu_cores: u32,
    pub cpu_threads: u32,
    pub cpu_max_mhz: u32,
    pub board_manufacturer: String,
    pub board_product: String,
    pub bios_version: String,
    pub gpus: Vec<GpuDevice>,
    pub memory: Vec<MemoryModule>,
    pub displays: Vec<DisplayDevice>,
    pub smbus_devices: Vec<BusDevice>,
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct EcSnapshot {
    pub available: bool,
    pub cpu_temp_c: Option<u8>,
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
    pub battery_remaining_mwh: Option<u32>,
    pub battery_full_mwh: Option<u32>,
    pub battery_design_mwh: Option<u32>,
    pub battery_design_mah: Option<u32>,
    pub battery_cycle_count: Option<u32>,
    pub battery_charge_rate_mw: Option<u32>,
    pub battery_discharge_rate_mw: Option<u32>,
    pub charge_limit_enabled: Option<bool>,
    pub charge_limit_start: Option<u8>,
    pub charge_limit_stop: Option<u8>,
    pub cpu_freq_mhz: Option<f32>,
    pub cpu_power_w: Option<f32>,
    pub cpu_voltage_v: Option<f32>,
    pub cpu_util_pct: Option<u8>,
    pub mem_total_mb: Option<u64>,
    pub mem_used_pct: Option<u8>,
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
    // Raw known EC registers (address, value) for the hardware/I2C page.
    pub ec_registers: Vec<(u8, u8)>,
    // Static hardware inventory (CPU/GPU/RAM/display/SMBus devices).
    pub inventory: HardwareInventory,
}
