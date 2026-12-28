#![allow(dead_code)]
//! Touchpad status, HID capability probing and safe Windows Precision Touchpad settings.
//!
//! Field findings (Clevo / Terrans Force T1000, ACPI\SYN1220):
//! - Hardware path: ACPI\SYN1220 ("Synaptics SMBus TouchPad") is bound to i8042prt + SynTP
//!   upper filter (driver package oem9.inf, Synaptics 19.5.32.67, 2019-06-05). The HM370
//!   SMBus controller PCI\VEN_8086&DEV_A323 is owned by SmbDrvI (Smb_driver_Intel.sys,
//!   oem62.inf, Synaptics 19.3.4.226, 2020-06-12).
//! - SynTP.sys (19.5.32.67) is both the HID mini-driver (oem54.inf, SWC\VID_06CB&PID_000F)
//!   and the upper filter of the legacy mouse stack. It exposes four HID top-level
//!   collections; Col02 is a native Precision Touchpad collection (Usage Page 0x0D,
//!   Usage 0x05): report ID 3, 30-byte input report, five finger collections (Tip Switch,
//!   Confidence, Contact ID 0..5, 16-bit X/Y logical range 0..2112 / 0..1172 mapped to
//!   0..1056 / 0..586 himetric), contact count and scan time.
//! - Windows' Precision Touchpad stack consumes Col02 and keeps it open exclusively, so
//!   CreateFile(GENERIC_READ) on that collection fails with ERROR_SHARING_VIOLATION (32).
//!   User-mode custom gestures must therefore use RawInput: RegisterRawInputDevices with
//!   UsagePage 0x0D / Usage 0x05 and RIDEV_INPUTSINK, then parse WM_INPUT reports (report
//!   ID 3 + the layout above). Do not open the collection for write or send Feature/Output
//!   reports; this module only opens HID collections with desired access 0 to query caps.
//! - User settings are stored in HKCU\SOFTWARE\Microsoft\Windows\CurrentVersion\
//!   PrecisionTouchPad (TapsEnabled, ScrollDirection, ...). Only the documented user
//!   settings below are writable here, always with range validation and read-back.
//!   On Windows 11 24H2+ they are applied live via SystemParametersInfo
//!   (SPI_SETTOUCHPADPARAMETERS); direct registry writes alone are cached and only
//!   take effect after sign-in/reboot. Legacy Synaptics SynTP values are read-only.

use std::ffi::c_void;
use std::mem::size_of;
use std::ptr;

use windows::core::{GUID, PCSTR, PCWSTR, PWSTR};
use windows::Win32::Foundation::CloseHandle;
use windows::Win32::Storage::FileSystem::{
    CreateFileW, FILE_ATTRIBUTE_NORMAL, FILE_SHARE_READ, FILE_SHARE_WRITE, OPEN_EXISTING,
};
use windows::Win32::System::LibraryLoader::{GetProcAddress, LoadLibraryW};
use windows::Win32::System::Registry::{
    RegCloseKey, RegEnumKeyExW, RegGetValueW, RegOpenKeyExW, RegSetKeyValueW, HKEY,
    HKEY_CURRENT_USER, HKEY_LOCAL_MACHINE, KEY_READ, REG_DWORD, RRF_RT_REG_DWORD,
    RRF_RT_REG_EXPAND_SZ, RRF_RT_REG_MULTI_SZ, RRF_RT_REG_SZ,
};

const SPI_GETTOUCHPADPARAMETERS: u32 = 0x00AE;
const SPI_SETTOUCHPADPARAMETERS: u32 = 0x00AF;
const SPIF_UPDATEINIFILE: u32 = 0x01;
const SPIF_SENDCHANGE: u32 = 0x02;
const TOUCHPAD_PARAMETERS_VERSION_1: u32 = 1;

#[link(name = "user32")]
extern "system" {
    fn SystemParametersInfoW(
        uiaction: u32,
        uiparam: u32,
        pvparam: *mut c_void,
        fwinini: u32,
    ) -> i32;
}

/// Win32 TOUCHPAD_PARAMETERS (Windows 11 24H2+, build 26100+).
/// Bit layout per winuser.h: two 32-bit bitfields after legacyTouchpadFeatures.
#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
struct TouchpadParameters {
    version_number: u32,
    max_supported_contacts: u32,
    legacy_touchpad_features: u32,
    /// bit0 touchpadPresent, bit1 legacyTouchpadPresent, bit2 externalMousePresent,
    /// bit3 touchpadEnabled, bit4 touchpadActive, bit5 feedbackSupported,
    /// bit6 clickForceSupported, bits7..31 reserved.
    status_bits: u32,
    /// bit0 allowActiveWhenMousePresent, bit1 feedbackEnabled, bit2 tapEnabled,
    /// bit3 tapAndDragEnabled, bit4 twoFingerTapEnabled, bit5 rightClickZoneEnabled,
    /// bit6 mouseAccelSettingHonored, bit7 panEnabled, bit8 zoomEnabled,
    /// bit9 scrollDirectionReversed, bits10..31 reserved.
    user_bits: u32,
    sensitivity_level: u32,
    cursor_speed: u32,
    feedback_intensity: u32,
    click_force_sensitivity: u32,
    right_click_zone_width: u32,
    right_click_zone_height: u32,
}

fn touchpad_parameters_get() -> Option<TouchpadParameters> {
    let mut params = TouchpadParameters {
        version_number: TOUCHPAD_PARAMETERS_VERSION_1,
        ..Default::default()
    };
    let ok = unsafe {
        SystemParametersInfoW(
            SPI_GETTOUCHPADPARAMETERS,
            size_of::<TouchpadParameters>() as u32,
            (&mut params as *mut TouchpadParameters).cast(),
            0,
        )
    };
    if ok != 0 && params.version_number != 0 {
        Some(params)
    } else {
        None
    }
}

fn touchpad_parameters_set(params: &mut TouchpadParameters) -> Result<(), u32> {
    params.version_number = TOUCHPAD_PARAMETERS_VERSION_1;
    let ok = unsafe {
        SystemParametersInfoW(
            SPI_SETTOUCHPADPARAMETERS,
            size_of::<TouchpadParameters>() as u32,
            (params as *mut TouchpadParameters).cast(),
            SPIF_UPDATEINIFILE | SPIF_SENDCHANGE,
        )
    };
    if ok != 0 {
        Ok(())
    } else {
        Err(std::io::Error::last_os_error().raw_os_error().unwrap_or(0) as u32)
    }
}

fn ptp_bit(params: &TouchpadParameters, key: &str) -> Option<(bool, u32)> {
    // Returns (is_user_bits, bit index)
    let bit = match key {
        "LeaveOnWithMouse" => (false, 0),
        "TapsEnabled" => (false, 2),
        "TapAndDrag" => (false, 3),
        "TwoFingerTapEnabled" => (false, 4),
        "RightClickZoneEnabled" => (false, 5),
        "PanEnabled" => (false, 7),
        "ZoomEnabled" => (false, 8),
        "ScrollDirection" => (false, 9),
        _ => {
            let _ = params;
            return None;
        }
    };
    Some(bit)
}

fn ptp_value(params: &TouchpadParameters, key: &str) -> Option<i32> {
    if key == "AAPThreshold" {
        return Some(params.sensitivity_level as i32);
    }
    if key == "CursorSpeed" {
        return Some(params.cursor_speed as i32);
    }
    let (word, bit) = ptp_bit(params, key)?;
    let bits = if word { params.user_bits } else { params.user_bits };
    let _ = word;
    Some(((bits >> bit) & 1) as i32)
}

fn ptp_set_value(params: &mut TouchpadParameters, key: &str, value: i32) -> bool {
    if key == "AAPThreshold" {
        params.sensitivity_level = value as u32;
        return true;
    }
    if key == "CursorSpeed" {
        params.cursor_speed = value as u32;
        return true;
    }
    let Some((_word, bit)) = ptp_bit(params, key) else {
        return false;
    };
    if value != 0 {
        params.user_bits |= 1u32 << bit;
    } else {
        params.user_bits &= !(1u32 << bit);
    }
    true
}

const SYN_VENDOR_ID: u16 = 0x06CB;
const SYN_PRODUCT_ID: u16 = 0x000F;
const HIDP_STATUS_SUCCESS: i32 = 0x0011_0000;
const HIDP_INPUT: i32 = 0;
const DIGCF_PRESENT: u32 = 0x0000_0002;
const DIGCF_DEVICEINTERFACE: u32 = 0x0000_0010;
const GENERIC_READ: u32 = 0x8000_0000;
const CR_SUCCESS: u32 = 0;
const CR_BUFFER_SMALL: u32 = 26;
const DN_HAS_PROBLEM: u32 = 0x0000_0400;

const PTP_KEY: &str = "SOFTWARE\\Microsoft\\Windows\\CurrentVersion\\PrecisionTouchPad";
const PTP_STATUS_KEY: &str = "SOFTWARE\\Microsoft\\Windows\\CurrentVersion\\PrecisionTouchPad\\Status";
const PTP_IGNORED_MICE_KEY: &str =
    "SOFTWARE\\Microsoft\\Windows\\CurrentVersion\\PrecisionTouchpad\\IgnoredExternalMice";
const PTP_LEGACY_MOUSE_ID: &str = "HID\\VID_06CB&PID_000F&Col01";

const ACPI_SYN_ROOT: &str = "SYSTEM\\CurrentControlSet\\Enum\\ACPI\\SYN1220";
const SWD_DRIVERENUM_ROOT: &str = "SYSTEM\\CurrentControlSet\\Enum\\SWD\\DRIVERENUM";
const PCI_ENUM_ROOT: &str = "SYSTEM\\CurrentControlSet\\Enum\\PCI";
const CLASS_ROOT: &str = "SYSTEM\\CurrentControlSet\\Control\\Class";
const SERVICES_ROOT: &str = "SYSTEM\\CurrentControlSet\\Services";

const SYN_OEM_TOUCHPAD_KEY: &str = "SOFTWARE\\Synaptics\\OEM\\TouchPad";
const SYN_OEM_INSTALL_KEY: &str = "SOFTWARE\\Synaptics\\SynTP\\Install";
const SYN_SMB_KEY: &str = "SOFTWARE\\Synaptics\\SmbDrv";
const SYN_HKCU_ROOT: &str = "Software\\Synaptics\\SynTP";

/// Documented Windows Precision Touchpad user settings (HKCU) that may be written safely.
/// Ranges follow Microsoft's "Precision touchpad tuning" documentation.
const PTP_WRITABLE_SPECS: &[(&str, i32, i32)] = &[
    ("AAPThreshold", 0, 4),
    ("CursorSpeed", 1, 20),
    ("LeaveOnWithMouse", 0, 1),
    ("PanEnabled", 0, 1),
    ("RightClickZoneEnabled", 0, 1),
    ("ScrollDirection", 0, 1),
    ("TapAndDrag", 0, 1),
    ("TapsEnabled", 0, 1),
    ("TwoFingerTapEnabled", 0, 1),
    ("ZoomEnabled", 0, 1),
];

/// Legacy Synaptics SynTP values shown read-only (driver/control panel defaults & prefs).
const SYNAPTICS_SETTING_KEYS: &[(&str, &str, &str)] = &[
    ("HKLM", "SOFTWARE\\Synaptics\\SynTP\\2FGesture", "2FVerticalScrollingEnabled"),
    ("HKLM", "SOFTWARE\\Synaptics\\SynTP\\2FGesture", "2FHorizontalScrollingEnabled"),
    ("HKLM", "SOFTWARE\\Synaptics\\SynTP\\2FGesture", "ScrollMethod"),
    ("HKLM", "SOFTWARE\\Synaptics\\SynTP\\2FGesture", "ScrollSpeedSliderScale"),
    ("HKLM", "SOFTWARE\\Synaptics\\SynTP\\2FGesture", "ScrollInertiaEnabled"),
    ("HKLM", "SOFTWARE\\Synaptics\\SynTP\\2FGesture", "PinchEnabled"),
    ("HKLM", "SOFTWARE\\Synaptics\\SynTP\\2FGesture", "PinchScale"),
    ("HKLM", "SOFTWARE\\Synaptics\\SynTP\\3FGesture", "3FGestureEnabled"),
    ("HKLM", "SOFTWARE\\Synaptics\\SynTP\\3FGesture", "3FGestureAction"),
    ("HKLM", "SOFTWARE\\Synaptics\\SynTP\\4FGesture", "4FGestureEnabled"),
    ("HKLM", "SOFTWARE\\Synaptics\\SynTP\\4FGesture", "4FGestureAction"),
    ("HKLM", "SOFTWARE\\Synaptics\\SynTP\\TouchPad", "PalmDetectConfig"),
    ("HKLM", "SOFTWARE\\Synaptics\\SynTP\\TouchPad", "DisableDevice"),
    ("HKLM", "SOFTWARE\\Synaptics\\SynTP\\Win10", "3FingerTapAction"),
    ("HKLM", "SOFTWARE\\Synaptics\\SynTP\\Win10", "4FingerTapAction"),
    ("HKLM", "SOFTWARE\\Synaptics\\SynTP\\Win10", "UWPGesturesMask"),
    ("HKLM", "SOFTWARE\\Synaptics\\SynTP\\Defaults", "TouchThreshold"),
    ("HKLM", "SOFTWARE\\Synaptics\\SynTP\\Defaults", "MultiFingerTouchThreshold"),
    ("HKLM", "SOFTWARE\\Synaptics\\SynTP\\Defaults", "PointerMotionSpeed"),
    ("HKLM", "SOFTWARE\\Synaptics\\SynTP\\Defaults", "ClickPadButtonMode"),
    ("HKLM", "SOFTWARE\\Synaptics\\SynTP\\Defaults", "PalmRT"),
    ("HKLM", "SOFTWARE\\Synaptics\\SynTP\\MFGesture", "GestureFingerFilterOptions"),
    ("HKCU", "Software\\Synaptics\\SynTP", "MouseSpeedLevel"),
    ("HKCU", "Software\\Synaptics\\SynTP", "EmulateMouseButtonSwap"),
];

/// HID capabilities of the Synaptics Precision Touchpad collection (Usage Page 0x0D, Usage 0x05).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct HidCapabilities {
    pub path: String,
    pub vendor_id: u16,
    pub product_id: u16,
    pub version_number: u16,
    pub product: String,
    pub manufacturer: String,
    pub serial_number: String,
    pub usage_page: u16,
    pub usage: u16,
    pub input_report_len: u16,
    pub output_report_len: u16,
    pub feature_report_len: u16,
    pub report_id: Option<u8>,
    pub max_contacts: u8,
    pub contact_id_max: u8,
    pub logical_max_x: u32,
    pub logical_max_y: u32,
    pub physical_max_x: u32,
    pub physical_max_y: u32,
    pub has_contact_count: bool,
    pub has_scan_time: bool,
    pub has_button_pad: bool,
    /// True if user-mode CreateFile(GENERIC_READ) succeeds on this collection.
    /// On the T1000's active PTP stack this is normally false (sharing violation 32),
    /// so touch contacts must be read through RawInput WM_INPUT instead.
    pub direct_read_accessible: bool,
}

/// One touchpad setting read from the registry.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct TouchpadSetting {
    pub key: String,
    pub value: i32,
    pub source: String,
    pub writable: bool,
    pub min: i32,
    pub max: i32,
}

/// Snapshot of the touchpad device stack, HID multi-touch capabilities and settings.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct TouchpadInfo {
    pub available: bool,
    pub device_name: String,
    pub instance_id: String,
    pub status: String,
    pub problem_code: u32,
    pub driver_version: String,
    pub driver_date: String,
    pub driver_provider: String,
    pub driver_inf: String,
    pub service: String,
    pub upper_filters: Vec<String>,
    pub driver_stack: Vec<String>,
    pub hardware_ids: Vec<String>,
    pub children: Vec<String>,

    pub hid_present: bool,
    pub hid_instance_id: String,
    pub hid_driver_version: String,
    pub hid_driver_provider: String,
    pub hid_driver_inf: String,
    pub hid_lower_filters: Vec<String>,
    pub syn_service_present: bool,

    pub hid_path: Option<String>,
    pub hid_usage_page: Option<u16>,
    pub hid_usage: Option<u16>,
    pub ptp_supported: bool,
    pub ptp_enabled: Option<bool>,
    pub legacy_mouse_collection_ignored: bool,
    pub max_contacts: Option<u8>,
    pub contact_id_max: Option<u8>,
    pub logical_max_x: Option<u32>,
    pub logical_max_y: Option<u32>,
    pub physical_max_x: Option<u32>,
    pub physical_max_y: Option<u32>,
    pub input_report_len: Option<u16>,
    pub feature_report_len: Option<u16>,
    pub report_id: Option<u8>,
    pub has_button_pad: Option<bool>,
    pub hid_caps: Option<HidCapabilities>,

    pub firmware_version: Option<u32>,
    pub max_fw_finger_report: Option<u8>,
    pub serial_number: Option<String>,
    pub touchpad_type: Option<u32>,
    pub oem_profile: Option<String>,

    pub smbus_service: Option<String>,
    pub smbus_service_present: bool,
    pub smbus_driver_version: Option<String>,
    pub smbus_driver_inf: Option<String>,

    pub ptp_settings: Vec<TouchpadSetting>,
    pub synaptics_settings: Vec<TouchpadSetting>,
    pub notes: Vec<String>,
}

/// Returns the writable range for a supported Windows Precision Touchpad setting key.
pub fn ptp_setting_range(key: &str) -> Option<(i32, i32)> {
    PTP_WRITABLE_SPECS
        .iter()
        .find(|(name, _, _)| *name == key)
        .map(|(_, min, max)| (*min, *max))
}

/// Read-only probe of the touchpad stack, HID PTP capabilities, and current settings.
pub fn probe() -> TouchpadInfo {
    let mut info = TouchpadInfo::default();

    // ---- ACPI\SYN1220 legacy device node ----
    let Some(acpi_inst) = reg_first_subkey(HKEY_LOCAL_MACHINE, ACPI_SYN_ROOT, None) else {
        info.notes
            .push("未找到 ACPI\\SYN1220 触摸板设备节点。".to_string());
        return info;
    };
    info.available = true;
    info.instance_id = format!("ACPI\\SYN1220\\{acpi_inst}");
    let inst_key = format!("{ACPI_SYN_ROOT}\\{acpi_inst}");
    info.hardware_ids = reg_read_strings(HKEY_LOCAL_MACHINE, &inst_key, "HardwareID");
    info.service = reg_read_string(HKEY_LOCAL_MACHINE, &inst_key, "Service").unwrap_or_default();
    info.upper_filters = reg_read_strings(HKEY_LOCAL_MACHINE, &inst_key, "UpperFilters");
    if let Some(driver_ref) = reg_read_string(HKEY_LOCAL_MACHINE, &inst_key, "Driver") {
        let class_key = format!("{CLASS_ROOT}\\{driver_ref}");
        info.driver_version =
            reg_read_string(HKEY_LOCAL_MACHINE, &class_key, "DriverVersion").unwrap_or_default();
        info.driver_date =
            reg_read_string(HKEY_LOCAL_MACHINE, &class_key, "DriverDate").unwrap_or_default();
        info.driver_provider =
            reg_read_string(HKEY_LOCAL_MACHINE, &class_key, "ProviderName").unwrap_or_default();
        info.driver_inf =
            reg_read_string(HKEY_LOCAL_MACHINE, &class_key, "InfPath").unwrap_or_default();
        info.device_name = reg_read_string(HKEY_LOCAL_MACHINE, &class_key, "DriverDesc")
            .map(|s| strip_inf_prefix(&s))
            .filter(|s| !s.is_empty())
            .or_else(|| {
                reg_read_string(HKEY_LOCAL_MACHINE, &inst_key, "DeviceDesc")
                    .map(|s| strip_inf_prefix(&s))
            })
            .unwrap_or_else(|| "Synaptics SMBus TouchPad".to_string());
    }
    if info.device_name.is_empty() {
        info.device_name = "Synaptics SMBus TouchPad".to_string();
    }

    // ---- Device node status / driver stack via Configuration Manager ----
    if let Some(cm) = cm_device_info(&info.instance_id) {
        info.problem_code = cm.problem_code;
        info.status = if cm.problem_code == 0 && (cm.status_flags & DN_HAS_PROBLEM) == 0 {
            "OK".to_string()
        } else {
            format!("Problem({})", cm.problem_code)
        };
        info.driver_stack = cm.stack;
        info.children = cm.children;
    } else {
        info.status = "Unknown".to_string();
    }

    // ---- Synaptics HID mini-driver child (SWC\VID_06CB&PID_000F) ----
    if let Some(hid_inst) = reg_first_subkey(
        HKEY_LOCAL_MACHINE,
        SWD_DRIVERENUM_ROOT,
        Some("SynHidMini"),
    ) {
        info.hid_present = true;
        info.hid_instance_id = format!("SWD\\DRIVERENUM\\{hid_inst}");
        let hid_key = format!("{SWD_DRIVERENUM_ROOT}\\{hid_inst}");
        if let Some(driver_ref) = reg_read_string(HKEY_LOCAL_MACHINE, &hid_key, "Driver") {
            let class_key = format!("{CLASS_ROOT}\\{driver_ref}");
            info.hid_driver_version =
                reg_read_string(HKEY_LOCAL_MACHINE, &class_key, "DriverVersion").unwrap_or_default();
            info.hid_driver_provider =
                reg_read_string(HKEY_LOCAL_MACHINE, &class_key, "ProviderName").unwrap_or_default();
            info.hid_driver_inf =
                reg_read_string(HKEY_LOCAL_MACHINE, &class_key, "InfPath").unwrap_or_default();
        }
        info.hid_lower_filters = reg_read_strings(HKEY_LOCAL_MACHINE, &hid_key, "LowerFilters");
    }
    info.syn_service_present = reg_first_subkey(
        HKEY_LOCAL_MACHINE,
        SWD_DRIVERENUM_ROOT,
        Some("SynService"),
    )
    .is_some();

    // ---- Synaptics HID PTP collection capabilities ----
    if let Some(caps) = read_hid_capabilities() {
        info.hid_path = Some(caps.path.clone());
        info.hid_usage_page = Some(caps.usage_page);
        info.hid_usage = Some(caps.usage);
        info.ptp_supported = caps.usage_page == 0x000D && caps.usage == 0x0005 && caps.max_contacts > 0;
        info.max_contacts = Some(caps.max_contacts);
        info.contact_id_max = Some(caps.contact_id_max);
        info.logical_max_x = Some(caps.logical_max_x);
        info.logical_max_y = Some(caps.logical_max_y);
        info.physical_max_x = Some(caps.physical_max_x);
        info.physical_max_y = Some(caps.physical_max_y);
        info.input_report_len = Some(caps.input_report_len);
        info.feature_report_len = Some(caps.feature_report_len);
        info.report_id = caps.report_id;
        info.has_button_pad = Some(caps.has_button_pad);
        if !caps.serial_number.is_empty() {
            info.serial_number = Some(caps.serial_number.clone());
        }
        info.hid_caps = Some(caps);
    }

    // ---- Synaptics OEM device data (firmware, geometry, serial) ----
    info.firmware_version = reg_read_dword(HKEY_LOCAL_MACHINE, SYN_OEM_TOUCHPAD_KEY, "FirmwareVersion");
    info.max_fw_finger_report = reg_read_dword(
        HKEY_LOCAL_MACHINE,
        SYN_OEM_TOUCHPAD_KEY,
        "MaxFWFingerReport",
    )
    .map(|v| v.min(255) as u8);
    if info.serial_number.is_none() {
        info.serial_number = reg_read_dword(HKEY_LOCAL_MACHINE, SYN_OEM_TOUCHPAD_KEY, "SerialNumber")
            .map(|v| v.to_string());
    }
    info.touchpad_type = reg_read_dword(HKEY_LOCAL_MACHINE, SYN_OEM_TOUCHPAD_KEY, "TouchPadType");
    info.oem_profile = reg_read_string(HKEY_LOCAL_MACHINE, SYN_OEM_INSTALL_KEY, "OEM");

    // ---- HM370 SMBus controller owner: SmbDrvI ----
    info.smbus_service_present = reg_key_exists(
        HKEY_LOCAL_MACHINE,
        &format!("{SERVICES_ROOT}\\SmbDrvI"),
    );
    if let Some(pci_dev) = reg_first_subkey(
        HKEY_LOCAL_MACHINE,
        PCI_ENUM_ROOT,
        Some("VEN_8086&DEV_A323"),
    ) {
        let pci_parent = format!("{PCI_ENUM_ROOT}\\{pci_dev}");
        if let Some(pci_inst) = reg_first_subkey(HKEY_LOCAL_MACHINE, &pci_parent, None) {
            let pci_key = format!("{pci_parent}\\{pci_inst}");
            info.smbus_service = reg_read_string(HKEY_LOCAL_MACHINE, &pci_key, "Service");
            if let Some(driver_ref) = reg_read_string(HKEY_LOCAL_MACHINE, &pci_key, "Driver") {
                let class_key = format!("{CLASS_ROOT}\\{driver_ref}");
                info.smbus_driver_version =
                    reg_read_string(HKEY_LOCAL_MACHINE, &class_key, "DriverVersion");
                info.smbus_driver_inf =
                    reg_read_string(HKEY_LOCAL_MACHINE, &class_key, "InfPath");
            }
        }
    }
    if info.smbus_driver_version.is_none() {
        info.smbus_driver_version = reg_read_string(HKEY_LOCAL_MACHINE, SYN_SMB_KEY, "DriverVersion");
    }

    // ---- Windows Precision Touchpad state + user settings ----
    info.ptp_enabled =
        reg_read_dword(HKEY_CURRENT_USER, PTP_STATUS_KEY, "Enabled").map(|v| v != 0);
    info.legacy_mouse_collection_ignored =
        reg_read_dword(HKEY_LOCAL_MACHINE, PTP_IGNORED_MICE_KEY, PTP_LEGACY_MOUSE_ID).is_some();

    let live_ptp = touchpad_parameters_get();
    for (key, min, max) in PTP_WRITABLE_SPECS {
        let live = live_ptp.as_ref().and_then(|p| ptp_value(p, key));
        let v = live.map(|x| x as u32).or_else(|| reg_read_dword(HKEY_CURRENT_USER, PTP_KEY, key));
        if let Some(v) = v {
            info.ptp_settings.push(TouchpadSetting {
                key: (*key).to_string(),
                value: v as i32,
                source: if live.is_some() {
                    "SystemParametersInfo(SPI_GETTOUCHPADPARAMETERS)".to_string()
                } else {
                    format!("HKCU\\{PTP_KEY}")
                },
                writable: true,
                min: *min,
                max: *max,
            });
        }
    }
    // Present on T1000 but not in the documented user-settings table: expose read-only.
    if let Some(v) = reg_read_dword(HKEY_CURRENT_USER, PTP_KEY, "EnableEdgy") {
        info.ptp_settings.push(TouchpadSetting {
            key: "EnableEdgy".to_string(),
            value: v as i32,
            source: format!("HKCU\\{PTP_KEY}"),
            writable: false,
            min: 0,
            max: 1,
        });
    }

    // ---- Legacy Synaptics SynTP settings (read-only) ----
    for (root_label, subkey, name) in SYNAPTICS_SETTING_KEYS {
        let root = if *root_label == "HKLM" {
            HKEY_LOCAL_MACHINE
        } else {
            HKEY_CURRENT_USER
        };
        if let Some(v) = reg_read_dword(root, subkey, name) {
            info.synaptics_settings.push(TouchpadSetting {
                key: (*name).to_string(),
                value: v as i32,
                source: format!("{root_label}\\{subkey}"),
                writable: false,
                min: 0,
                max: 0,
            });
        }
    }
    // Per-device node: HKCU\Software\Synaptics\SynTP\TouchPadSMB...\DisableDevice
    if let Some(sub) = reg_first_subkey(
        HKEY_CURRENT_USER,
        SYN_HKCU_ROOT,
        Some("TouchPadSMB"),
    ) {
        if let Some(v) = reg_read_dword(HKEY_CURRENT_USER, &format!("{SYN_HKCU_ROOT}\\{sub}"), "DisableDevice") {
            info.synaptics_settings.push(TouchpadSetting {
                key: "DisableDevice".to_string(),
                value: v as i32,
                source: format!("HKCU\\{SYN_HKCU_ROOT}\\{sub}"),
                writable: false,
                min: 0,
                max: 1,
            });
        }
    }

    // ---- Human-readable summary notes ----
    if let Some(caps) = &info.hid_caps {
        info.notes.push(format!(
            "HID PTP 集合：UsagePage 0x{:04X} / Usage 0x{:04X}，报告 ID {}，输入报告 {} 字节，最多 {} 触点（联系人 ID 上限 {}），逻辑范围 {}×{}，物理范围 {}×{}。",
            caps.usage_page,
            caps.usage,
            caps.report_id.map(|v| v.to_string()).unwrap_or_else(|| "?".into()),
            caps.input_report_len,
            caps.max_contacts,
            caps.contact_id_max,
            caps.logical_max_x,
            caps.logical_max_y,
            caps.physical_max_x,
            caps.physical_max_y
        ));
        if caps.direct_read_accessible {
            info.notes.push(
                "HID 触点集合当前允许用户态直接只读打开；仍建议只读取输入报告，不写 Feature/Output。"
                    .to_string(),
            );
        } else {
            info.notes.push(
                "Windows PTP 栈正独占 HID 触点集合（CreateFile 只读打开被拒绝），自定义多指手势请用 RawInput：UsagePage 0x0D / Usage 0x05，RIDEV_INPUTSINK，读取 WM_INPUT（报告 ID 3，30 字节）。"
                    .to_string(),
            );
        }
    } else if info.hid_present {
        info.notes.push(
            "已找到 Synaptics HID 子设备，但未能读取 UsagePage 0x0D / Usage 0x05 的 PTP 集合能力。"
                .to_string(),
        );
    }
    if info.ptp_supported && info.ptp_enabled == Some(true) {
        info.notes.push(
            "Windows 精确式触摸板（PTP）已启用，系统设置中的轻触/滚动/缩放等选项由 HKCU PrecisionTouchPad 控制。"
                .to_string(),
        );
    }
    if !info.hid_lower_filters.is_empty() || !info.upper_filters.is_empty() {
        info.notes.push(format!(
            "驱动栈：{}；HID 小驱动过滤：{}；SMBus 控制器驱动：{} {}。",
            if info.driver_stack.is_empty() {
                "未知".to_string()
            } else {
                info.driver_stack.join(" -> ")
            },
            if info.hid_lower_filters.is_empty() {
                "-".to_string()
            } else {
                info.hid_lower_filters.join(", ")
            },
            info.smbus_service.clone().unwrap_or_else(|| "SmbDrvI".into()),
            info.smbus_driver_version.clone().unwrap_or_default()
        ));
    }

    info
}

/// Re-probe the touchpad (same as [`probe`]; provided for callers that refresh periodically).
pub fn refresh() -> TouchpadInfo {
    probe()
}

/// Safely write one whitelisted Windows Precision Touchpad user setting (HKCU) with read-back.
///
/// Only keys listed by [`ptp_setting_range`] are accepted; invalid keys and out-of-range values
/// are rejected before touching the registry. The value is read back after writing; if the
/// read-back does not match, the original value is restored and an error is returned.
pub fn set_setting(key: &str, value: i32) -> Result<(), String> {
    let Some((min, max)) = ptp_setting_range(key) else {
        return Err(format!("不支持写入的触摸板设置：{key}"));
    };
    if value < min || value > max {
        return Err(format!("{key} 的合法范围为 {min}..={max}（收到 {value}）"));
    }

    // Preferred path (Windows 11 24H2+, build 26027+): change the live PTP settings
    // through SystemParametersInfo. Registry writes alone are cached by the shell/HID
    // stack and do not take effect until the next sign-in or reboot.
    if let Some(original) = touchpad_parameters_get() {
        let mut next = original;
        if !ptp_set_value(&mut next, key, value) {
            return Err(format!("不支持写入的触摸板设置：{key}"));
        }
        touchpad_parameters_set(&mut next)
            .map_err(|e| format!("SystemParametersInfo 写入 {key} 失败（Win32 错误 {e}）"))?;
        let readback = touchpad_parameters_get();
        let live = readback.as_ref().and_then(|p| ptp_value(p, key));
        if live == Some(value) {
            return Ok(());
        }
        // Try to restore original through the same API, then fall back to registry.
        let mut restore = original;
        let _ = touchpad_parameters_set(&mut restore);
        if readback.is_some() {
            return Err(format!(
                "{key} 回读校验失败（期望 {value}，实际 {}），已恢复原值 {}",
                live.map(|v| v.to_string()).unwrap_or_else(|| "—".into()),
                ptp_value(&original, key).unwrap_or(0)
            ));
        }
    }

    // Fallback for older Windows builds without SPI_{GET,SET}TOUCHPADPARAMETERS:
    // write HKCU with read-back verification and restore on mismatch.
    let original = reg_read_dword(HKEY_CURRENT_USER, PTP_KEY, key)
        .ok_or_else(|| format!("未找到当前用户的 PTP 设置 {key}，拒绝创建新值"))?;
    let subkey_w = wide(PTP_KEY);
    let name_w = wide(key);
    let new_raw = value as u32;
    let status = unsafe {
        RegSetKeyValueW(
            HKEY_CURRENT_USER,
            PCWSTR(subkey_w.as_ptr()),
            PCWSTR(name_w.as_ptr()),
            REG_DWORD.0,
            Some((&new_raw as *const u32).cast()),
            4,
        )
    };
    if status.0 != 0 {
        return Err(format!("写入 {key} 失败（Win32 错误 {}）", status.0));
    }
    match reg_read_dword(HKEY_CURRENT_USER, PTP_KEY, key) {
        Some(v) if v == new_raw => Ok(()),
        other => {
            let _ = unsafe {
                RegSetKeyValueW(
                    HKEY_CURRENT_USER,
                    PCWSTR(subkey_w.as_ptr()),
                    PCWSTR(name_w.as_ptr()),
                    REG_DWORD.0,
                    Some((&original as *const u32).cast()),
                    4,
                )
            };
            Err(format!(
                "{key} 回读校验失败（期望 {}，实际 {}），已尝试恢复原值 {}",
                value,
                other.map(|v| v.to_string()).unwrap_or_else(|| "缺失".into()),
                original
            ))
        }
    }
}

// ---------------------------------------------------------------------------
// Registry helpers
// ---------------------------------------------------------------------------

fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

fn reg_key_exists(root: HKEY, subkey: &str) -> bool {
    let sk = wide(subkey);
    let mut key = HKEY::default();
    let status = unsafe { RegOpenKeyExW(root, PCWSTR(sk.as_ptr()), Some(0), KEY_READ, &mut key) };
    if status.0 == 0 {
        let _ = unsafe { RegCloseKey(key) };
        true
    } else {
        false
    }
}

fn reg_first_subkey(root: HKEY, subkey: &str, prefix: Option<&str>) -> Option<String> {
    let sk = wide(subkey);
    let mut key = HKEY::default();
    let status = unsafe { RegOpenKeyExW(root, PCWSTR(sk.as_ptr()), Some(0), KEY_READ, &mut key) };
    if status.0 != 0 {
        return None;
    }
    let prefix_lower = prefix.map(|p| p.to_ascii_lowercase());
    let mut index = 0u32;
    let mut found = None;
    loop {
        let mut name_buf = [0u16; 256];
        let mut name_len = name_buf.len() as u32;
        let st = unsafe {
            RegEnumKeyExW(
                key,
                index,
                Some(PWSTR(name_buf.as_mut_ptr())),
                &mut name_len,
                None,
                None,
                None,
                None,
            )
        };
        if st.0 != 0 {
            break;
        }
        let name = String::from_utf16_lossy(&name_buf[..name_len as usize]);
        let matches = match &prefix_lower {
            Some(p) => name.to_ascii_lowercase().starts_with(p),
            None => true,
        };
        if matches {
            found = Some(name);
            break;
        }
        index += 1;
    }
    let _ = unsafe { RegCloseKey(key) };
    found
}

fn reg_read_dword(root: HKEY, subkey: &str, name: &str) -> Option<u32> {
    let sk = wide(subkey);
    let nm = wide(name);
    let mut value = 0u32;
    let mut size = 4u32;
    let status = unsafe {
        RegGetValueW(
            root,
            PCWSTR(sk.as_ptr()),
            PCWSTR(nm.as_ptr()),
            RRF_RT_REG_DWORD,
            None,
            Some((&mut value as *mut u32).cast()),
            Some(&mut size),
        )
    };
    (status.0 == 0 && size >= 4).then_some(value)
}

fn reg_read_string(root: HKEY, subkey: &str, name: &str) -> Option<String> {
    let sk = wide(subkey);
    let nm = wide(name);
    for flags in [RRF_RT_REG_SZ, RRF_RT_REG_EXPAND_SZ] {
        let mut buf = [0u16; 1024];
        let mut size = (buf.len() * 2) as u32;
        let status = unsafe {
            RegGetValueW(
                root,
                PCWSTR(sk.as_ptr()),
                PCWSTR(nm.as_ptr()),
                flags,
                None,
                Some(buf.as_mut_ptr().cast()),
                Some(&mut size),
            )
        };
        if status.0 == 0 {
            let chars = (size as usize / 2).saturating_sub(1).min(buf.len());
            return Some(String::from_utf16_lossy(&buf[..chars]));
        }
    }
    None
}

fn reg_read_multi_sz(root: HKEY, subkey: &str, name: &str) -> Vec<String> {
    let sk = wide(subkey);
    let nm = wide(name);
    let mut buf = vec![0u16; 4096];
    let mut size = (buf.len() * 2) as u32;
    let status = unsafe {
        RegGetValueW(
            root,
            PCWSTR(sk.as_ptr()),
            PCWSTR(nm.as_ptr()),
            RRF_RT_REG_MULTI_SZ,
            None,
            Some(buf.as_mut_ptr().cast()),
            Some(&mut size),
        )
    };
    if status.0 != 0 {
        return Vec::new();
    }
    let count = (size as usize / 2).min(buf.len());
    parse_wide_string_list(&buf[..count])
}

fn reg_read_strings(root: HKEY, subkey: &str, name: &str) -> Vec<String> {
    let multi = reg_read_multi_sz(root, subkey, name);
    if !multi.is_empty() {
        return multi;
    }
    match reg_read_string(root, subkey, name) {
        Some(s) => s
            .split(|c: char| c == '\0' || c.is_whitespace())
            .map(|p| p.trim())
            .filter(|p| !p.is_empty())
            .map(|p| p.to_string())
            .collect(),
        None => Vec::new(),
    }
}

fn parse_wide_string_list(units: &[u16]) -> Vec<String> {
    let mut out = Vec::new();
    let mut cur = Vec::new();
    for &u in units {
        if u == 0 {
            if cur.is_empty() {
                break;
            }
            out.push(String::from_utf16_lossy(&cur));
            cur.clear();
        } else {
            cur.push(u);
        }
    }
    if !cur.is_empty() {
        out.push(String::from_utf16_lossy(&cur));
    }
    out
}

fn strip_inf_prefix(text: &str) -> String {
    match text.rfind(';') {
        Some(idx) => text[idx + 1..].trim().to_string(),
        None => text.trim().to_string(),
    }
}

// ---------------------------------------------------------------------------
// Configuration Manager (cfgmgr32) helpers: status, problem code, driver stack
// ---------------------------------------------------------------------------

#[repr(C)]
#[derive(Clone, Copy)]
struct DevPropKey {
    fmtid: GUID,
    pid: u32,
}

const DEVPKEY_DEVICE_CHILDREN: DevPropKey = DevPropKey {
    fmtid: GUID::from_u128(0x4340a6c5_93fa_4706_972c_7b648008a5a7),
    pid: 7,
};
const DEVPKEY_DEVICE_STACK: DevPropKey = DevPropKey {
    fmtid: GUID::from_u128(0x540b947e_8b40_45bc_a8a2_6a0b894cbda2),
    pid: 14,
};

type FnCMLocateDevNodeW = unsafe extern "system" fn(*mut u32, *const u16, u32) -> u32;
type FnCMGetDevNodeStatus = unsafe extern "system" fn(*mut u32, *mut u32, u32, u32) -> u32;
type FnCMGetDevNodePropertyW =
    unsafe extern "system" fn(u32, *const DevPropKey, *mut u32, *mut u8, *mut u32, u32) -> u32;

struct CmDeviceInfo {
    status_flags: u32,
    problem_code: u32,
    stack: Vec<String>,
    children: Vec<String>,
}

fn cm_device_info(instance_id: &str) -> Option<CmDeviceInfo> {
    unsafe {
        let locate: FnCMLocateDevNodeW = load_proc("cfgmgr32.dll", b"CM_Locate_DevNodeW\0")?;
        let get_status: FnCMGetDevNodeStatus = load_proc("cfgmgr32.dll", b"CM_Get_DevNode_Status\0")?;
        let get_prop: FnCMGetDevNodePropertyW =
            load_proc("cfgmgr32.dll", b"CM_Get_DevNode_PropertyW\0")?;
        let id = wide(instance_id);
        let mut devnode = 0u32;
        if locate(&mut devnode, id.as_ptr(), 0) != CR_SUCCESS {
            return None;
        }
        let mut status_flags = 0u32;
        let mut problem_code = 0u32;
        let status_ok = get_status(&mut status_flags, &mut problem_code, devnode, 0) == CR_SUCCESS;
        let stack = cm_string_list(get_prop, devnode, &DEVPKEY_DEVICE_STACK);
        let children = cm_string_list(get_prop, devnode, &DEVPKEY_DEVICE_CHILDREN);
        Some(CmDeviceInfo {
            status_flags: if status_ok { status_flags } else { 0 },
            problem_code: if status_ok { problem_code } else { 0 },
            stack,
            children,
        })
    }
}

unsafe fn cm_string_list(
    get_prop: FnCMGetDevNodePropertyW,
    devnode: u32,
    key: &DevPropKey,
) -> Vec<String> {
    let mut buf = vec![0u8; 1024];
    let mut size = buf.len() as u32;
    let mut ty = 0u32;
    let mut ret = get_prop(devnode, key, &mut ty, buf.as_mut_ptr(), &mut size, 0);
    if ret == CR_BUFFER_SMALL && size as usize > buf.len() {
        buf.resize(size as usize, 0);
        ret = get_prop(devnode, key, &mut ty, buf.as_mut_ptr(), &mut size, 0);
    }
    if ret != CR_SUCCESS {
        return Vec::new();
    }
    let bytes = &buf[..(size as usize).min(buf.len())];
    let units: Vec<u16> = bytes
        .chunks_exact(2)
        .map(|c| u16::from_le_bytes([c[0], c[1]]))
        .collect();
    parse_wide_string_list(&units)
}

// ---------------------------------------------------------------------------
// Dynamic function loading (avoids adding link dependencies or Cargo features)
// ---------------------------------------------------------------------------

unsafe fn load_proc<T: Copy>(module: &str, name: &[u8]) -> Option<T> {
    let module_w = wide(module);
    let hmodule = LoadLibraryW(PCWSTR(module_w.as_ptr())).ok()?;
    let proc = GetProcAddress(hmodule, PCSTR(name.as_ptr()))?;
    Some(std::mem::transmute_copy(&proc))
}

// ---------------------------------------------------------------------------
// HID capability probe (read-only, access = 0)
// ---------------------------------------------------------------------------

#[repr(C)]
struct SpDeviceInterfaceData {
    cb_size: u32,
    interface_class_guid: GUID,
    flags: u32,
    reserved: usize,
}

#[repr(C)]
#[derive(Clone, Copy)]
struct HidAttributes {
    size: u32,
    vendor_id: u16,
    product_id: u16,
    version_number: u16,
}

#[repr(C)]
#[derive(Clone, Copy)]
struct HidpCaps {
    usage: u16,
    usage_page: u16,
    input_report_byte_length: u16,
    output_report_byte_length: u16,
    feature_report_byte_length: u16,
    reserved: [u16; 17],
    number_link_collection_nodes: u16,
    number_input_button_caps: u16,
    number_input_value_caps: u16,
    number_input_data_indices: u16,
    number_output_button_caps: u16,
    number_output_value_caps: u16,
    number_output_data_indices: u16,
    number_feature_button_caps: u16,
    number_feature_value_caps: u16,
    number_feature_data_indices: u16,
}

impl Default for HidpCaps {
    fn default() -> Self {
        // SAFETY: all fields are plain integers / integer arrays.
        unsafe { std::mem::zeroed() }
    }
}

/// Shared layout of HIDP_VALUE_CAPS and HIDP_BUTTON_CAPS (72 bytes on x86/x64).
#[repr(C)]
#[derive(Clone, Copy)]
struct HidpRangeCaps {
    usage_page: u16,
    report_id: u8,
    is_alias: u8,
    bit_field: u16,
    link_collection: u16,
    link_usage: u16,
    link_usage_page: u16,
    is_range: u8,
    is_string_range: u8,
    is_designator_range: u8,
    is_absolute: u8,
    has_null: u8,
    reserved: u8,
    bit_size: u16,
    report_count: u16,
    reserved2: [u16; 5],
    units_exp: u32,
    units: u32,
    logical_min: i32,
    logical_max: i32,
    physical_min: i32,
    physical_max: i32,
    usage_min: u16,
    usage_max: u16,
    string_min: u16,
    string_max: u16,
    designator_min: u16,
    designator_max: u16,
    data_index_min: u16,
    data_index_max: u16,
}

impl Default for HidpRangeCaps {
    fn default() -> Self {
        // SAFETY: all fields are plain integers / integer arrays.
        unsafe { std::mem::zeroed() }
    }
}

type FnHidDGetHidGuid = unsafe extern "system" fn(*mut GUID);
type FnHidDGetAttributes = unsafe extern "system" fn(*mut c_void, *mut HidAttributes) -> u8;
type FnHidDGetPreparsedData = unsafe extern "system" fn(*mut c_void, *mut *mut c_void) -> u8;
type FnHidDFreePreparsedData = unsafe extern "system" fn(*mut c_void) -> u8;
type FnHidDGetString = unsafe extern "system" fn(*mut c_void, *mut c_void, u32) -> u8;
type FnHidPGetCaps = unsafe extern "system" fn(*mut c_void, *mut HidpCaps) -> i32;
type FnHidPGetValueCaps =
    unsafe extern "system" fn(i32, *mut HidpRangeCaps, *mut u16, *mut c_void) -> i32;
type FnHidPGetButtonCaps =
    unsafe extern "system" fn(i32, *mut HidpRangeCaps, *mut u16, *mut c_void) -> i32;
type FnSetupDiGetClassDevsW =
    unsafe extern "system" fn(*const GUID, *const c_void, *mut c_void, u32) -> *mut c_void;
type FnSetupDiEnumDeviceInterfaces = unsafe extern "system" fn(
    *mut c_void,
    *mut c_void,
    *const GUID,
    u32,
    *mut SpDeviceInterfaceData,
) -> i32;
type FnSetupDiGetDeviceInterfaceDetailW = unsafe extern "system" fn(
    *mut c_void,
    *mut SpDeviceInterfaceData,
    *mut c_void,
    u32,
    *mut u32,
    *mut c_void,
) -> i32;
type FnSetupDiDestroyDeviceInfoList = unsafe extern "system" fn(*mut c_void) -> i32;

/// Query the Synaptics Precision Touchpad HID collection capabilities without writing anything.
///
/// Collections are opened with desired access 0 (query-only) and closed immediately.
/// Returns None if the HID stack, hid.dll/setupapi.dll, or the Synaptics PTP collection
/// (VID 0x06CB / PID 0x000F, Usage Page 0x0D, Usage 0x05) is unavailable.
pub fn read_hid_capabilities() -> Option<HidCapabilities> {
    unsafe {
        let get_hid_guid: FnHidDGetHidGuid = load_proc("hid.dll", b"HidD_GetHidGuid\0")?;
        let get_attributes: FnHidDGetAttributes = load_proc("hid.dll", b"HidD_GetAttributes\0")?;
        let get_preparsed: FnHidDGetPreparsedData =
            load_proc("hid.dll", b"HidD_GetPreparsedData\0")?;
        let free_preparsed: FnHidDFreePreparsedData =
            load_proc("hid.dll", b"HidD_FreePreparsedData\0")?;
        let get_product: FnHidDGetString = load_proc("hid.dll", b"HidD_GetProductString\0")?;
        let get_manufacturer: FnHidDGetString =
            load_proc("hid.dll", b"HidD_GetManufacturerString\0")?;
        let get_serial: FnHidDGetString = load_proc("hid.dll", b"HidD_GetSerialNumberString\0")?;
        let get_caps: FnHidPGetCaps = load_proc("hid.dll", b"HidP_GetCaps\0")?;
        let get_value_caps: FnHidPGetValueCaps = load_proc("hid.dll", b"HidP_GetValueCaps\0")?;
        let get_button_caps: FnHidPGetButtonCaps = load_proc("hid.dll", b"HidP_GetButtonCaps\0")?;
        let get_class_devs: FnSetupDiGetClassDevsW =
            load_proc("setupapi.dll", b"SetupDiGetClassDevsW\0")?;
        let enum_interfaces: FnSetupDiEnumDeviceInterfaces =
            load_proc("setupapi.dll", b"SetupDiEnumDeviceInterfaces\0")?;
        let get_detail: FnSetupDiGetDeviceInterfaceDetailW =
            load_proc("setupapi.dll", b"SetupDiGetDeviceInterfaceDetailW\0")?;
        let destroy_list: FnSetupDiDestroyDeviceInfoList =
            load_proc("setupapi.dll", b"SetupDiDestroyDeviceInfoList\0")?;

        let mut hid_guid = GUID::zeroed();
        get_hid_guid(&mut hid_guid);
        let set = get_class_devs(
            &hid_guid,
            ptr::null(),
            ptr::null_mut(),
            DIGCF_PRESENT | DIGCF_DEVICEINTERFACE,
        );
        if set.is_null() || set as isize == -1 {
            return None;
        }

        let mut result = None;
        let mut index = 0u32;
        loop {
            let mut did = SpDeviceInterfaceData {
                cb_size: size_of::<SpDeviceInterfaceData>() as u32,
                interface_class_guid: GUID::zeroed(),
                flags: 0,
                reserved: 0,
            };
            if enum_interfaces(set, ptr::null_mut(), &hid_guid, index, &mut did) == 0 {
                break;
            }
            index += 1;
            let Some(path) = interface_detail_path(get_detail, set, &mut did) else {
                continue;
            };
            let path_w = wide(&path);
            let Ok(handle) = CreateFileW(
                PCWSTR(path_w.as_ptr()),
                0,
                FILE_SHARE_READ | FILE_SHARE_WRITE,
                None,
                OPEN_EXISTING,
                FILE_ATTRIBUTE_NORMAL,
                None,
            ) else {
                continue;
            };
            let h = handle.0 as *mut c_void;
            let mut attrs = HidAttributes {
                size: size_of::<HidAttributes>() as u32,
                vendor_id: 0,
                product_id: 0,
                version_number: 0,
            };
            if get_attributes(h, &mut attrs) == 0
                || attrs.vendor_id != SYN_VENDOR_ID
                || attrs.product_id != SYN_PRODUCT_ID
            {
                let _ = CloseHandle(handle);
                continue;
            }
            let mut pp: *mut c_void = ptr::null_mut();
            if get_preparsed(h, &mut pp) == 0 || pp.is_null() {
                let _ = CloseHandle(handle);
                continue;
            }
            let mut caps = HidpCaps::default();
            if get_caps(pp, &mut caps) != HIDP_STATUS_SUCCESS
                || caps.usage_page != 0x000D
                || caps.usage != 0x0005
            {
                free_preparsed(pp);
                let _ = CloseHandle(handle);
                continue;
            }

            let mut out = HidCapabilities {
                path: path.clone(),
                vendor_id: attrs.vendor_id,
                product_id: attrs.product_id,
                version_number: attrs.version_number,
                product: hid_string(h, get_product),
                manufacturer: hid_string(h, get_manufacturer),
                serial_number: hid_string(h, get_serial),
                usage_page: caps.usage_page,
                usage: caps.usage,
                input_report_len: caps.input_report_byte_length,
                output_report_len: caps.output_report_byte_length,
                feature_report_len: caps.feature_report_byte_length,
                ..Default::default()
            };

            let value_count = caps.number_input_value_caps as usize;
            if value_count > 0 {
                let mut vc = vec![HidpRangeCaps::default(); value_count];
                let mut len = value_count.min(u16::MAX as usize) as u16;
                let st = get_value_caps(HIDP_INPUT, vc.as_mut_ptr(), &mut len, pp);
                if st == HIDP_STATUS_SUCCESS || len > 0 {
                    let count = (len as usize).min(value_count);
                    for c in &vc[..count] {
                        if c.report_id != 0 && out.report_id.is_none() {
                            out.report_id = Some(c.report_id);
                        }
                        if c.is_range != 0 {
                            continue;
                        }
                        if c.usage_page == 0x000D && c.usage_min == 0x0051 {
                            // Contact Identifier: one value cap per finger collection.
                            out.max_contacts = out.max_contacts.saturating_add(1);
                            out.contact_id_max = out
                                .contact_id_max
                                .max(c.logical_max.clamp(0, 255) as u8);
                        } else if c.usage_page == 0x0001 && c.usage_min == 0x0030 {
                            out.logical_max_x = out.logical_max_x.max(c.logical_max.max(0) as u32);
                            out.physical_max_x =
                                out.physical_max_x.max(c.physical_max.max(0) as u32);
                        } else if c.usage_page == 0x0001 && c.usage_min == 0x0031 {
                            out.logical_max_y = out.logical_max_y.max(c.logical_max.max(0) as u32);
                            out.physical_max_y =
                                out.physical_max_y.max(c.physical_max.max(0) as u32);
                        } else if c.usage_page == 0x000D && c.usage_min == 0x0054 {
                            out.has_contact_count = true;
                        } else if c.usage_page == 0x000D && c.usage_min == 0x0056 {
                            out.has_scan_time = true;
                        }
                    }
                }
            }

            let button_count = caps.number_input_button_caps as usize;
            if button_count > 0 {
                let mut bc = vec![HidpRangeCaps::default(); button_count];
                let mut len = button_count.min(u16::MAX as usize) as u16;
                let st = get_button_caps(HIDP_INPUT, bc.as_mut_ptr(), &mut len, pp);
                if st == HIDP_STATUS_SUCCESS || len > 0 {
                    let count = (len as usize).min(button_count);
                    out.has_button_pad = bc[..count].iter().any(|c| c.usage_page == 0x0009);
                }
            }

            // Read-only open probe: detect whether the PTP stack holds Col02 exclusively.
            if let Ok(read_handle) = CreateFileW(
                PCWSTR(path_w.as_ptr()),
                GENERIC_READ,
                FILE_SHARE_READ | FILE_SHARE_WRITE,
                None,
                OPEN_EXISTING,
                FILE_ATTRIBUTE_NORMAL,
                None,
            ) {
                out.direct_read_accessible = true;
                let _ = CloseHandle(read_handle);
            }

            result = Some(out);
            free_preparsed(pp);
            let _ = CloseHandle(handle);
            break;
        }
        destroy_list(set);
        result
    }
}

unsafe fn interface_detail_path(
    get_detail: FnSetupDiGetDeviceInterfaceDetailW,
    set: *mut c_void,
    did: &mut SpDeviceInterfaceData,
) -> Option<String> {
    let mut needed = 0u32;
    let _ = get_detail(set, did, ptr::null_mut(), 0, &mut needed, ptr::null_mut());
    if needed < 8 {
        return None;
    }
    let mut buf = vec![0u8; needed as usize];
    let cb_size: u32 = if cfg!(target_pointer_width = "64") { 8 } else { 6 };
    (buf.as_mut_ptr() as *mut u32).write_unaligned(cb_size);
    if get_detail(
        set,
        did,
        buf.as_mut_ptr().cast(),
        needed,
        &mut needed,
        ptr::null_mut(),
    ) == 0
    {
        return None;
    }
    let max_units = buf.len().saturating_sub(4) / 2;
    let mut units = Vec::new();
    for i in 0..max_units {
        let ch = (buf.as_ptr().add(4 + i * 2) as *const u16).read_unaligned();
        if ch == 0 {
            break;
        }
        units.push(ch);
    }
    if units.is_empty() {
        None
    } else {
        Some(String::from_utf16_lossy(&units))
    }
}

unsafe fn hid_string(h: *mut c_void, f: FnHidDGetString) -> String {
    let mut buf = [0u16; 256];
    if f(h, buf.as_mut_ptr().cast(), (buf.len() * 2) as u32) == 0 {
        return String::new();
    }
    let mut len = 0usize;
    while len < buf.len() && buf[len] != 0 {
        len += 1;
    }
    String::from_utf16_lossy(&buf[..len])
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;

    struct Restore {
        key: &'static str,
        original: i32,
    }

    impl Drop for Restore {
        fn drop(&mut self) {
            let _ = set_setting(self.key, self.original);
        }
    }

    #[test]
    fn probe_reports_ptp_touchpad() {
        let info = probe();
        assert!(info.available, "ACPI\\SYN1220 device should be present");
        assert_eq!(info.status, "OK");
        assert_eq!(info.driver_version, "19.5.32.67");
        assert_eq!(info.driver_provider, "Synaptics");
        assert_eq!(info.driver_inf, "oem9.inf");
        assert_eq!(info.service, "i8042prt");
        assert!(info.upper_filters.iter().any(|f| f.eq_ignore_ascii_case("SynTP")));
        assert!(info
            .driver_stack
            .iter()
            .any(|s| s.to_ascii_lowercase().contains("syntp")));
        assert!(info.hid_present);
        assert_eq!(info.hid_driver_version, "19.5.32.67");
        assert_eq!(info.hid_driver_inf, "oem54.inf");
        assert_eq!(info.smbus_driver_version.as_deref(), Some("19.3.4.226"));
        assert!(info.smbus_service_present);

        let caps = info.hid_caps.expect("Synaptics PTP HID collection");
        assert_eq!(caps.usage_page, 0x000D);
        assert_eq!(caps.usage, 0x0005);
        assert_eq!(caps.report_id, Some(3));
        assert_eq!(caps.input_report_len, 30);
        assert_eq!(caps.max_contacts, 5);
        assert_eq!(caps.logical_max_x, 2112);
        assert_eq!(caps.logical_max_y, 1172);
        assert_eq!(caps.physical_max_x, 1056);
        assert_eq!(caps.physical_max_y, 586);
        assert!(caps.has_contact_count);
        assert!(caps.has_scan_time);
        assert!(!caps.direct_read_accessible);

        assert!(info.ptp_supported);
        assert_eq!(info.ptp_enabled, Some(true));
        assert_eq!(info.max_contacts, Some(5));
        assert_eq!(info.firmware_version, Some(258));
        assert_eq!(info.max_fw_finger_report, Some(5));
        assert!(info
            .ptp_settings
            .iter()
            .any(|s| s.key == "TapsEnabled" && s.writable));
        assert!(info
            .synaptics_settings
            .iter()
            .any(|s| s.key == "3FGestureEnabled" && !s.writable));
    }

    #[test]
    fn set_setting_rejects_unknown_and_out_of_range() {
        assert!(set_setting("NotASetting", 1).is_err());
        assert!(set_setting("TapsEnabled", 2).is_err());
        assert!(set_setting("CursorSpeed", 0).is_err());
        assert!(set_setting("AAPThreshold", 5).is_err());
        assert!(set_setting("EnableEdgy", 0).is_err());
    }

    #[test]
    fn set_setting_toggle_and_restore() {
        let Some(original) = reg_read_dword(HKEY_CURRENT_USER, PTP_KEY, "TapsEnabled") else {
            return; // not a Precision Touchpad system
        };
        let original = original as i32;
        let toggled = if original == 0 { 1 } else { 0 };
        let _restore = Restore {
            key: "TapsEnabled",
            original,
        };
        set_setting("TapsEnabled", toggled).expect("write TapsEnabled");
        assert_eq!(
            reg_read_dword(HKEY_CURRENT_USER, PTP_KEY, "TapsEnabled"),
            Some(toggled as u32)
        );
        set_setting("TapsEnabled", original).expect("restore TapsEnabled");
        assert_eq!(
            reg_read_dword(HKEY_CURRENT_USER, PTP_KEY, "TapsEnabled"),
            Some(original as u32)
        );
    }
}