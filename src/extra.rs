#![allow(dead_code)]
//! Extra hardware controls for Clevo/Terrans Force T1000 (i7-8750H / GTX 1070 Max-Q / HM370).
//!
//! Everything in this module is self-contained and verified on the target machine:
//! - Windows power schemes: enumerate with PowerEnumerate/PowerReadFriendlyName (powrprof.dll),
//!   switch with "powercfg /setactive <guid>" (CREATE_NO_WINDOW), never persists anything itself.
//! - Windows Power Mode overlay: dynamically resolve PowerGetActiveOverlayScheme /
//!   PowerGetEffectiveOverlayScheme / PowerSetActiveOverlayScheme from powrprof.dll. This Windows
//!   build exports PowerSetActiveOverlayScheme + PowerGetEffectiveOverlayScheme but not
//!   PowerGetActiveOverlayScheme, so the effective (AC) overlay is used for reading.
//! - Display modes: dynamic user32.dll EnumDisplayDevicesW / EnumDisplaySettingsW /
//!   ChangeDisplaySettingsExW (Win32_Graphics_Gdi feature is not enabled in Cargo.toml), targeting
//!   the primary display. Changes are temporary (no CDS_UPDATEREGISTRY).
//! - Clevo extras: read-only CLEVO_GET WMI probes (BIOS_special_feature_list, Aero, GetRadioStateForWirless)
//!   and the radio registry value. Deliberately NO writes for GPU MUX / XMP / airplane mode.

use std::collections::HashSet;
use std::ffi::c_void;
use std::mem::size_of;
use std::os::windows::process::CommandExt;
use std::process::{Command, Stdio};

use windows::core::{s, w, BSTR, GUID, Interface, PCSTR, PCWSTR};
use windows::Win32::Foundation::{FreeLibrary, LocalFree, HLOCAL, HMODULE};
use windows::Win32::System::Com::{
    CoCreateInstance, CoInitializeEx, CoInitializeSecurity, CoSetProxyBlanket, CLSCTX_INPROC_SERVER,
    COINIT_MULTITHREADED, EOAC_NONE, RPC_C_AUTHN_LEVEL_CALL, RPC_C_AUTHN_LEVEL_DEFAULT,
    RPC_C_IMP_LEVEL_IMPERSONATE,
};
use windows::Win32::System::LibraryLoader::{GetProcAddress, LoadLibraryW};
use windows::Win32::System::Power::{
    PowerEnumerate, PowerGetActiveScheme, PowerReadFriendlyName, ACCESS_SCHEME,
};
use windows::Win32::System::Registry::{RegGetValueW, HKEY_LOCAL_MACHINE, RRF_RT_REG_DWORD};
use windows::Win32::System::Variant::{
    VARIANT, VT_BOOL, VT_BSTR, VT_I1, VT_I2, VT_I4, VT_I8, VT_UI1, VT_UI2, VT_UI4, VT_UI8,
};
use windows::Win32::System::Wmi::{
    IWbemClassObject, IWbemLocator, IWbemServices, WbemLocator, WBEM_GENERIC_FLAG_TYPE,
};

const CREATE_NO_WINDOW: u32 = 0x0800_0000;
const CLEVO_INSTANCE_PATH: &str = "CLEVO_GET.InstanceName=\"ACPI\\\\PNP0C14\\\\0_0\"";
const CLEVO_FEATURE_GPU_SWITCH: u32 = 1 << 20; // HkeyTray: SupportMSHybrid_dGPUSwicth
const CLEVO_FEATURE_XMP: u32 = 1 << 24; // HkeyTray: SupportXMP

// ---------------------------------------------------------------------------
// 1) Power schemes and Windows Power Mode overlay
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Default, PartialEq)]
pub struct PowerScheme {
    pub id: String,
    pub name: String,
    pub active: bool,
}

fn format_guid(g: &GUID) -> String {
    format!(
        "{:08x}-{:04x}-{:04x}-{:02x}{:02x}-{:02x}{:02x}{:02x}{:02x}{:02x}{:02x}",
        g.data1,
        g.data2,
        g.data3,
        g.data4[0],
        g.data4[1],
        g.data4[2],
        g.data4[3],
        g.data4[4],
        g.data4[5],
        g.data4[6],
        g.data4[7]
    )
}

fn active_power_scheme_guid() -> Option<GUID> {
    unsafe {
        let mut ptr: *mut GUID = std::ptr::null_mut();
        let rc = PowerGetActiveScheme(None, &mut ptr);
        if rc.0 != 0 || ptr.is_null() {
            return None;
        }
        let guid = *ptr;
        let _ = LocalFree(Some(HLOCAL(ptr.cast::<c_void>())));
        Some(guid)
    }
}

fn power_scheme_name(guid: &GUID) -> Option<String> {
    unsafe {
        let mut size: u32 = 0;
        let _ = PowerReadFriendlyName(
            None,
            Some(guid as *const GUID),
            None,
            None,
            None,
            &mut size,
        );
        if size == 0 || size > 4096 {
            return None;
        }
        let mut buffer = vec![0u8; size as usize];
        let mut size2 = size;
        let rc = PowerReadFriendlyName(
            None,
            Some(guid as *const GUID),
            None,
            None,
            Some(buffer.as_mut_ptr()),
            &mut size2,
        );
        if rc.0 != 0 {
            return None;
        }
        let units: Vec<u16> = buffer
            .chunks_exact(2)
            .map(|pair| u16::from_le_bytes([pair[0], pair[1]]))
            .collect();
        let end = units.iter().position(|&c| c == 0).unwrap_or(units.len());
        let name = String::from_utf16_lossy(&units[..end]).trim().to_string();
        if name.is_empty() {
            None
        } else {
            Some(name)
        }
    }
}

/// Enumerate power schemes via PowrProf (same list as "powercfg /list").
/// Returns an empty Vec if enumeration fails.
pub fn power_schemes() -> Vec<PowerScheme> {
    let active = active_power_scheme_guid();
    let mut result = Vec::new();
    let mut index: u32 = 0;
    loop {
        if index > 512 {
            break;
        }
        let mut guid = GUID::zeroed();
        let mut size = size_of::<GUID>() as u32;
        let rc = unsafe {
            PowerEnumerate(
                None,
                None,
                None,
                ACCESS_SCHEME,
                index,
                Some((&mut guid as *mut GUID).cast::<u8>()),
                &mut size,
            )
        };
        if rc.0 != 0 {
            break;
        }
        if size as usize >= size_of::<GUID>() {
            let id = format_guid(&guid);
            let name = power_scheme_name(&guid).unwrap_or_else(|| id.clone());
            let is_active = active.map(|a| a == guid).unwrap_or(false);
            result.push(PowerScheme {
                id,
                name,
                active: is_active,
            });
        }
        index += 1;
    }
    result
}

/// Switch the active Windows power scheme using "powercfg /setactive <guid>" without a console window.
pub fn set_power_scheme(id: &str) -> Result<(), String> {
    let id = id.trim();
    let guid = GUID::try_from(id)
        .map_err(|_| "无效的电源方案 GUID（需要 36 位标准 GUID 字符串）".to_string())?;
    let status = Command::new("powercfg")
        .args(["/setactive", id])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .creation_flags(CREATE_NO_WINDOW)
        .status()
        .map_err(|e| format!("无法运行 powercfg：{e}"))?;
    if !status.success() {
        return Err(format!(
            "切换电源方案失败（powercfg 退出码 {}），请确认 GUID 有效并尝试以管理员身份运行",
            status.code().unwrap_or(-1)
        ));
    }
    if let Some(now) = active_power_scheme_guid() {
        if now != guid {
            return Err(format!(
                "切换电源方案失败：当前活动方案仍为 {}（可能需要管理员权限）",
                format_guid(&now)
            ));
        }
    }
    Ok(())
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PowerOverlay {
    BestPowerEfficiency,
    Balanced,
    BestPerformance,
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct OverlayState {
    pub supported: bool,
    pub active: Option<PowerOverlay>,
}

const GUID_BEST_EFFICIENCY_OVERLAY: GUID = GUID::from_values(
    0x961c_c777,
    0x2547,
    0x4f9d,
    [0x81, 0x74, 0x7d, 0x86, 0x18, 0x1b, 0x8a, 0x7a],
);
const GUID_LEGACY_BETTER_PERF_OVERLAY: GUID = GUID::from_values(
    0x3af9_b8d9,
    0x7c97,
    0x431d,
    [0xad, 0x78, 0x34, 0xa8, 0xbf, 0xea, 0x43, 0x9f],
);
const GUID_BEST_PERFORMANCE_OVERLAY: GUID = GUID::from_values(
    0xded5_74b5,
    0x45a0,
    0x4f42,
    [0x87, 0x37, 0x46, 0x34, 0x5c, 0x09, 0xc2, 0x38],
);

fn overlay_from_guid(guid: &GUID) -> Option<PowerOverlay> {
    if *guid == GUID_BEST_EFFICIENCY_OVERLAY {
        Some(PowerOverlay::BestPowerEfficiency)
    } else if *guid == GUID::zeroed() || *guid == GUID_LEGACY_BETTER_PERF_OVERLAY {
        Some(PowerOverlay::Balanced)
    } else if *guid == GUID_BEST_PERFORMANCE_OVERLAY {
        Some(PowerOverlay::BestPerformance)
    } else {
        None
    }
}

fn overlay_to_guid(mode: PowerOverlay) -> GUID {
    match mode {
        PowerOverlay::BestPowerEfficiency => GUID_BEST_EFFICIENCY_OVERLAY,
        PowerOverlay::Balanced => GUID::zeroed(),
        PowerOverlay::BestPerformance => GUID_BEST_PERFORMANCE_OVERLAY,
    }
}

struct LoadedModule(HMODULE);

impl Drop for LoadedModule {
    fn drop(&mut self) {
        unsafe {
            let _ = FreeLibrary(self.0);
        }
    }
}

unsafe fn resolve_proc<T: Copy>(module: HMODULE, name: PCSTR) -> Option<T> {
    let proc = GetProcAddress(module, name)?;
    Some(std::mem::transmute_copy::<unsafe extern "system" fn() -> isize, T>(&proc))
}

type OverlayGetFn = unsafe extern "system" fn(*mut GUID) -> u32;
type OverlaySetFn = unsafe extern "system" fn(GUID) -> u32;

struct OverlayApi {
    _module: LoadedModule,
    get_active: Option<OverlayGetFn>,
    get_effective: Option<OverlayGetFn>,
    set: Option<OverlaySetFn>,
}

fn load_overlay_api() -> Option<OverlayApi> {
    unsafe {
        let module = LoadedModule(LoadLibraryW(w!("powrprof.dll")).ok()?);
        let get_active = resolve_proc::<OverlayGetFn>(module.0, s!("PowerGetActiveOverlayScheme"));
        let get_effective =
            resolve_proc::<OverlayGetFn>(module.0, s!("PowerGetEffectiveOverlayScheme"));
        let set = resolve_proc::<OverlaySetFn>(module.0, s!("PowerSetActiveOverlayScheme"));
        Some(OverlayApi {
            _module: module,
            get_active,
            get_effective,
            set,
        })
    }
}

fn read_overlay_guid(api: &OverlayApi) -> Option<GUID> {
    let func = api.get_active.or(api.get_effective)?;
    let mut guid = GUID::zeroed();
    let rc = unsafe { func(&mut guid) };
    if rc == 0 {
        Some(guid)
    } else {
        None
    }
}

/// Read the Windows Power Mode overlay (Best power efficiency / Balanced / Best performance).
/// Uses PowerGetActiveOverlayScheme when exported, otherwise PowerGetEffectiveOverlayScheme.
pub fn overlay_state() -> OverlayState {
    let Some(api) = load_overlay_api() else {
        return OverlayState::default();
    };
    if api.set.is_none() {
        return OverlayState::default();
    }
    let Some(guid) = read_overlay_guid(&api) else {
        return OverlayState::default();
    };
    OverlayState {
        supported: true,
        active: overlay_from_guid(&guid),
    }
}

/// Set the active Windows Power Mode overlay through powrprof!PowerSetActiveOverlayScheme.
pub fn set_power_overlay(mode: PowerOverlay) -> Result<(), String> {
    let Some(api) = load_overlay_api() else {
        return Err("无法加载 powrprof.dll，不能设置 Windows 电源模式".to_string());
    };
    let Some(set) = api.set else {
        return Err("当前 Windows 版本不支持 Power Mode 叠加层 API（缺少 PowerSetActiveOverlayScheme）".to_string());
    };
    let target = overlay_to_guid(mode);
    let rc = unsafe { set(target) };
    if rc != 0 {
        return Err(format!(
            "设置 Windows 电源模式失败（PowerSetActiveOverlayScheme 错误码 {rc}）"
        ));
    }
    if let Some(now) = read_overlay_guid(&api) {
        if now != target {
            return Err(format!(
                "设置 Windows 电源模式后校验失败：当前叠加层 GUID 为 {}",
                format_guid(&now)
            ));
        }
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// 2) Display modes (dynamic user32.dll; Win32_Graphics_Gdi is not enabled)
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Default, PartialEq)]
pub struct DisplayMode {
    pub width: u32,
    pub height: u32,
    pub refresh_hz: u32,
    pub current: bool,
}

const ENUM_CURRENT_SETTINGS: u32 = 0xFFFF_FFFF;
const CDS_TEST: u32 = 0x0000_0002;
const DISP_CHANGE_SUCCESSFUL: i32 = 0;
const DM_PELSWIDTH: u32 = 0x0008_0000;
const DM_PELSHEIGHT: u32 = 0x0010_0000;
const DM_DISPLAYFREQUENCY: u32 = 0x0040_0000;
const DISPLAY_DEVICE_PRIMARY_DEVICE: u32 = 0x0000_0004;

#[repr(C)]
#[derive(Clone, Copy)]
struct DevModeW {
    dm_device_name: [u16; 32],
    dm_spec_version: u16,
    dm_driver_version: u16,
    dm_size: u16,
    dm_driver_extra: u16,
    dm_fields: u32,
    dm_position_x: i32,
    dm_position_y: i32,
    dm_display_orientation: u32,
    dm_display_fixed_output: u32,
    dm_color: i16,
    dm_duplex: i16,
    dm_y_resolution: i16,
    dm_tt_option: i16,
    dm_collate: i16,
    dm_form_name: [u16; 32],
    dm_log_pixels: u16,
    dm_bits_per_pel: u32,
    dm_pels_width: u32,
    dm_pels_height: u32,
    dm_display_flags: u32,
    dm_display_frequency: u32,
    dm_icm_method: u32,
    dm_icm_intent: u32,
    dm_media_type: u32,
    dm_dither_type: u32,
    dm_reserved1: u32,
    dm_reserved2: u32,
    dm_panning_width: u32,
    dm_panning_height: u32,
}

impl DevModeW {
    fn zeroed() -> Self {
        unsafe { std::mem::zeroed() }
    }
}

#[repr(C)]
#[derive(Clone, Copy)]
struct DisplayDeviceW {
    cb: u32,
    device_name: [u16; 32],
    device_string: [u16; 128],
    state_flags: u32,
    device_id: [u16; 128],
    device_key: [u16; 128],
}

impl DisplayDeviceW {
    fn zeroed() -> Self {
        unsafe { std::mem::zeroed() }
    }
}

type EnumDisplaySettingsWFn =
    unsafe extern "system" fn(*const u16, u32, *mut DevModeW) -> i32;
type ChangeDisplaySettingsExWFn =
    unsafe extern "system" fn(*const u16, *mut DevModeW, *mut c_void, u32, *mut c_void) -> i32;
type EnumDisplayDevicesWFn =
    unsafe extern "system" fn(*const u16, u32, *mut DisplayDeviceW, u32) -> i32;

struct User32Display {
    _module: LoadedModule,
    enum_settings: EnumDisplaySettingsWFn,
    change_settings: ChangeDisplaySettingsExWFn,
    enum_devices: Option<EnumDisplayDevicesWFn>,
}

fn load_user32_display() -> Option<User32Display> {
    unsafe {
        let module = LoadedModule(LoadLibraryW(w!("user32.dll")).ok()?);
        let enum_settings =
            resolve_proc::<EnumDisplaySettingsWFn>(module.0, s!("EnumDisplaySettingsW"))?;
        let change_settings = resolve_proc::<ChangeDisplaySettingsExWFn>(
            module.0,
            s!("ChangeDisplaySettingsExW"),
        )?;
        let enum_devices =
            resolve_proc::<EnumDisplayDevicesWFn>(module.0, s!("EnumDisplayDevicesW"));
        Some(User32Display {
            _module: module,
            enum_settings,
            change_settings,
            enum_devices,
        })
    }
}

fn primary_display_name(enum_devices: Option<EnumDisplayDevicesWFn>) -> Option<[u16; 32]> {
    let func = enum_devices?;
    unsafe {
        for index in 0..32u32 {
            let mut device = DisplayDeviceW::zeroed();
            device.cb = size_of::<DisplayDeviceW>() as u32;
            if func(std::ptr::null(), index, &mut device, 0) == 0 {
                break;
            }
            if device.state_flags & DISPLAY_DEVICE_PRIMARY_DEVICE != 0 && device.device_name[0] != 0
            {
                return Some(device.device_name);
            }
        }
    }
    None
}

fn current_mode(api: &User32Display, device: *const u16) -> Option<DevModeW> {
    let mut dm = DevModeW::zeroed();
    dm.dm_size = size_of::<DevModeW>() as u16;
    let ok = unsafe { (api.enum_settings)(device, ENUM_CURRENT_SETTINGS, &mut dm) };
    if ok != 0 {
        Some(dm)
    } else {
        None
    }
}

/// Enumerate distinct 32-bit display modes for the primary monitor, including the current mode.
/// Returns an empty Vec if the display API is unavailable.
pub fn display_modes() -> Vec<DisplayMode> {
    let Some(api) = load_user32_display() else {
        return Vec::new();
    };
    let device_name = primary_display_name(api.enum_devices);
    let device = device_name
        .as_ref()
        .map(|name| name.as_ptr())
        .unwrap_or(std::ptr::null());
    let current = current_mode(&api, device);
    let mut modes: Vec<DisplayMode> = Vec::new();
    let mut seen: HashSet<(u32, u32, u32)> = HashSet::new();
    for index in 0..4096u32 {
        let mut dm = DevModeW::zeroed();
        dm.dm_size = size_of::<DevModeW>() as u16;
        let ok = unsafe { (api.enum_settings)(device, index, &mut dm) };
        if ok == 0 {
            break;
        }
        if dm.dm_bits_per_pel != 32
            || dm.dm_pels_width == 0
            || dm.dm_pels_height == 0
            || dm.dm_display_frequency == 0
        {
            continue;
        }
        let key = (dm.dm_pels_width, dm.dm_pels_height, dm.dm_display_frequency);
        if !seen.insert(key) {
            continue;
        }
        let is_current = current
            .map(|c| {
                c.dm_pels_width == key.0
                    && c.dm_pels_height == key.1
                    && c.dm_display_frequency == key.2
            })
            .unwrap_or(false);
        modes.push(DisplayMode {
            width: key.0,
            height: key.1,
            refresh_hz: key.2,
            current: is_current,
        });
    }
    if let Some(cur) = current {
        let known = modes.iter().any(|m| {
            m.width == cur.dm_pels_width
                && m.height == cur.dm_pels_height
                && m.refresh_hz == cur.dm_display_frequency
        });
        if !known && cur.dm_pels_width > 0 && cur.dm_pels_height > 0 {
            modes.push(DisplayMode {
                width: cur.dm_pels_width,
                height: cur.dm_pels_height,
                refresh_hz: cur.dm_display_frequency,
                current: true,
            });
        }
    }
    modes.sort_by(|a, b| {
        b.width
            .cmp(&a.width)
            .then_with(|| b.height.cmp(&a.height))
            .then_with(|| b.refresh_hz.cmp(&a.refresh_hz))
    });
    modes
}

/// Change the primary monitor mode. The mode must exist in display_modes().
/// Applied dynamically for the current session only (no CDS_UPDATEREGISTRY).
pub fn set_display_mode(width: u32, height: u32, refresh_hz: u32) -> Result<(), String> {
    if width == 0 || height == 0 || refresh_hz == 0 {
        return Err("无效的显示模式：宽、高、刷新率都必须大于 0".to_string());
    }
    let api = load_user32_display().ok_or_else(|| {
        "无法加载 user32.dll 显示设置 API（EnumDisplaySettingsW/ChangeDisplaySettingsExW）"
            .to_string()
    })?;
    let device_name = primary_display_name(api.enum_devices);
    let device = device_name
        .as_ref()
        .map(|name| name.as_ptr())
        .unwrap_or(std::ptr::null());
    let mut target: Option<DevModeW> = None;
    for index in 0..4096u32 {
        let mut dm = DevModeW::zeroed();
        dm.dm_size = size_of::<DevModeW>() as u16;
        let ok = unsafe { (api.enum_settings)(device, index, &mut dm) };
        if ok == 0 {
            break;
        }
        if dm.dm_bits_per_pel == 32
            && dm.dm_pels_width == width
            && dm.dm_pels_height == height
            && dm.dm_display_frequency == refresh_hz
        {
            target = Some(dm);
            break;
        }
    }
    let Some(mut dm) = target else {
        return Err(format!(
            "当前显示器不支持 {}x{}@{}Hz（请先从 display_modes() 选择）",
            width, height, refresh_hz
        ));
    };
    dm.dm_fields = DM_PELSWIDTH | DM_PELSHEIGHT | DM_DISPLAYFREQUENCY;
    unsafe {
        let test_rc = (api.change_settings)(
            device,
            &mut dm,
            std::ptr::null_mut(),
            CDS_TEST,
            std::ptr::null_mut(),
        );
        if test_rc != DISP_CHANGE_SUCCESSFUL {
            return Err(format!(
                "显示模式 {}x{}@{}Hz 不可用（ChangeDisplaySettingsEx 测试错误码 {test_rc}）",
                width, height, refresh_hz
            ));
        }
        let rc = (api.change_settings)(
            device,
            &mut dm,
            std::ptr::null_mut(),
            0,
            std::ptr::null_mut(),
        );
        if rc != DISP_CHANGE_SUCCESSFUL {
            return Err(format!(
                "切换显示模式 {}x{}@{}Hz 失败（ChangeDisplaySettingsEx 错误码 {rc}）",
                width, height, refresh_hz
            ));
        }
    }
    if let Some(cur) = current_mode(&api, device) {
        if cur.dm_pels_width != width
            || cur.dm_pels_height != height
            || cur.dm_display_frequency.abs_diff(refresh_hz) > 1
        {
            return Err(format!(
                "显示模式切换后校验不一致：当前为 {}x{}@{}Hz",
                cur.dm_pels_width, cur.dm_pels_height, cur.dm_display_frequency
            ));
        }
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// 3) Clevo-specific read-only extras (GPU switch, XMP, radio state)
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Default, PartialEq)]
pub struct ClevoExtrasInfo {
    pub feature_mask: Option<u32>,
    pub gpu_switch_supported: Option<bool>,
    pub gpu_switch_readonly: Option<u32>,
    pub xmp_supported: Option<bool>,
    pub system_radio_state: Option<u32>,
    pub wireless_radio_on: Option<bool>,
    pub notes: Vec<String>,
}

struct ClevoWmi {
    services: IWbemServices,
    class: IWbemClassObject,
}

impl ClevoWmi {
    fn open() -> Result<Self, String> {
        unsafe {
            let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
            let _ = CoInitializeSecurity(
                None,
                -1,
                None,
                None,
                RPC_C_AUTHN_LEVEL_DEFAULT,
                RPC_C_IMP_LEVEL_IMPERSONATE,
                None,
                EOAC_NONE,
                None,
            );
            let locator: IWbemLocator = CoCreateInstance(&WbemLocator, None, CLSCTX_INPROC_SERVER)
                .map_err(|e| format!("初始化 WMI 失败：{e}"))?;
            let services = locator
                .ConnectServer(
                    &BSTR::from("ROOT\\WMI"),
                    &BSTR::from(""),
                    &BSTR::from(""),
                    &BSTR::from(""),
                    0,
                    &BSTR::from(""),
                    None,
                )
                .map_err(|e| format!("连接 ROOT\\WMI 失败：{e}"))?;
            let _ = CoSetProxyBlanket(
                &services,
                10,
                0,
                PCWSTR::null(),
                RPC_C_AUTHN_LEVEL_CALL,
                RPC_C_IMP_LEVEL_IMPERSONATE,
                None,
                EOAC_NONE,
            );
            let mut class: Option<IWbemClassObject> = None;
            services
                .GetObject(
                    &BSTR::from("CLEVO_GET"),
                    WBEM_GENERIC_FLAG_TYPE(0),
                    None,
                    Some(&mut class),
                    None,
                )
                .map_err(|e| format!("打开 CLEVO_GET 类失败：{e}"))?;
            let class = class.ok_or_else(|| "CLEVO_GET 类不存在".to_string())?;
            Ok(Self { services, class })
        }
    }

    fn invoke_data(&self, method: &str) -> Result<Option<u32>, String> {
        unsafe {
            let name = BSTR::from(method);
            let mut in_sig: Option<IWbemClassObject> = None;
            let mut out_sig: Option<IWbemClassObject> = None;
            self.class
                .GetMethod(&name, 0, &mut in_sig, &mut out_sig)
                .map_err(|e| format!("WMI 获取方法 {method} 失败：{e}"))?;
            let in_params = match in_sig {
                Some(sig) => Some(
                    sig.SpawnInstance(0)
                        .map_err(|e| format!("WMI 创建 {method} 参数失败：{e}"))?,
                ),
                None => None,
            };
            let path = BSTR::from(CLEVO_INSTANCE_PATH);
            let mut out_params: Option<IWbemClassObject> = None;
            self.services
                .ExecMethod(
                    &path,
                    &name,
                    WBEM_GENERIC_FLAG_TYPE(0),
                    None,
                    in_params.as_ref(),
                    Some(&mut out_params),
                    None,
                )
                .map_err(|e| format!("WMI 调用 {method} 失败：{e}"))?;
            let Some(out_params) = out_params else {
                return Ok(None);
            };
            let mut value = VARIANT::default();
            out_params
                .Get(&BSTR::from("Data"), 0, &mut value, None, None)
                .map_err(|e| format!("WMI 读取 {method} 返回数据失败：{e}"))?;
            Ok(variant_to_u32(&value))
        }
    }
}

fn variant_to_i32(value: &VARIANT) -> Option<i32> {
    unsafe {
        let vt = value.vt();
        if vt == VT_UI1 {
            return Some(value.Anonymous.Anonymous.Anonymous.bVal as i32);
        }
        if vt == VT_I1 {
            return Some(value.Anonymous.Anonymous.Anonymous.cVal as i32);
        }
        if vt == VT_UI2 {
            return Some(value.Anonymous.Anonymous.Anonymous.uiVal as i32);
        }
        if vt == VT_I2 {
            return Some(value.Anonymous.Anonymous.Anonymous.iVal as i32);
        }
        if vt == VT_UI4 {
            return i32::try_from(value.Anonymous.Anonymous.Anonymous.ulVal).ok();
        }
        if vt == VT_I4 {
            return Some(value.Anonymous.Anonymous.Anonymous.lVal);
        }
        if vt == VT_UI8 {
            return i32::try_from(value.Anonymous.Anonymous.Anonymous.ullVal).ok();
        }
        if vt == VT_I8 {
            return i32::try_from(value.Anonymous.Anonymous.Anonymous.llVal).ok();
        }
        if vt == VT_BOOL {
            return Some((value.Anonymous.Anonymous.Anonymous.boolVal.0 != 0) as i32);
        }
        if vt == VT_BSTR {
            let text = BSTR::try_from(value).ok()?;
            return text.display().to_string().trim().parse::<i32>().ok();
        }
        i32::try_from(value).ok()
    }
}

fn variant_to_u32(value: &VARIANT) -> Option<u32> {
    unsafe {
        let vt = value.vt();
        if vt == VT_UI1 {
            return Some(value.Anonymous.Anonymous.Anonymous.bVal as u32);
        }
        if vt == VT_I1 {
            return Some(value.Anonymous.Anonymous.Anonymous.cVal as i32 as u32);
        }
        if vt == VT_UI2 {
            return Some(value.Anonymous.Anonymous.Anonymous.uiVal as u32);
        }
        if vt == VT_I2 {
            return Some(value.Anonymous.Anonymous.Anonymous.iVal as i32 as u32);
        }
        if vt == VT_UI4 {
            return Some(value.Anonymous.Anonymous.Anonymous.ulVal);
        }
        if vt == VT_I4 {
            return Some(value.Anonymous.Anonymous.Anonymous.lVal as u32);
        }
        if vt == VT_UI8 {
            return u32::try_from(value.Anonymous.Anonymous.Anonymous.ullVal).ok();
        }
        if vt == VT_I8 {
            return Some(value.Anonymous.Anonymous.Anonymous.llVal as u32);
        }
        if vt == VT_BOOL {
            return Some((value.Anonymous.Anonymous.Anonymous.boolVal.0 != 0) as u32);
        }
        if vt == VT_BSTR {
            let text = BSTR::try_from(value).ok()?;
            let owned = text.display().to_string();
            let s = owned.trim();
            return s
                .parse::<u32>()
                .ok()
                .or_else(|| s.parse::<u64>().ok().and_then(|v| u32::try_from(v).ok()))
                .or_else(|| s.parse::<i64>().ok().map(|v| v as u32));
        }
        variant_to_i32(value)
            .map(|v| v as u32)
            .or_else(|| u32::try_from(value).ok())
            .or_else(|| u16::try_from(value).map(|v| v as u32).ok())
            .or_else(|| u64::try_from(value).map(|v| v as u32).ok())
    }
}

fn radio_registry_state() -> Option<u32> {
    unsafe {
        let mut value = 0u32;
        let mut size = 4u32;
        let status = RegGetValueW(
            HKEY_LOCAL_MACHINE,
            w!("SYSTEM\\CurrentControlSet\\Control\\RadioManagement\\SystemRadioState"),
            w!(""),
            RRF_RT_REG_DWORD,
            None,
            Some((&mut value as *mut u32).cast()),
            Some(&mut size),
        );
        (status.0 == 0).then_some(value)
    }
}

struct ClevoWmiProbe {
    feature_mask: Option<u32>,
    gpu_switch_readonly: Option<u32>,
    wireless_radio_on: Option<u32>,
}

fn probe_clevo_wmi() -> Result<ClevoWmiProbe, String> {
    let wmi = ClevoWmi::open()?;
    let feature_mask = wmi.invoke_data("BIOS_special_feature_list")?;
    let gpu_switch_readonly = wmi.invoke_data("Aero")?;
    let wireless_radio_on = wmi.invoke_data("GetRadioStateForWirless")?;
    Ok(ClevoWmiProbe {
        feature_mask,
        gpu_switch_readonly,
        wireless_radio_on,
    })
}

/// Read-only snapshot of Clevo-specific extras. Never performs any writes.
pub fn clevo_extras_info() -> ClevoExtrasInfo {
    let mut info = ClevoExtrasInfo::default();
    info.system_radio_state = radio_registry_state();
    match info.system_radio_state {
        Some(0) => info
            .notes
            .push("飞行模式注册表 SystemRadioState=0（未开启飞行模式）".to_string()),
        Some(v) => info.notes.push(format!(
            "飞行模式注册表 SystemRadioState={v}（按 HkeyTray 语义：非 0 表示飞行模式开启）"
        )),
        None => info
            .notes
            .push("未能读取 SystemRadioState 注册表值".to_string()),
    }
    match probe_clevo_wmi() {
        Ok(probe) => {
            if let Some(mask) = probe.feature_mask {
                info.feature_mask = Some(mask);
                info.gpu_switch_supported = Some(mask & CLEVO_FEATURE_GPU_SWITCH != 0);
                info.xmp_supported = Some(mask & CLEVO_FEATURE_XMP != 0);
            } else {
                info.notes
                    .push("CLEVO_GET 未返回 BIOS_special_feature_list 数据".to_string());
            }
            info.gpu_switch_readonly = probe.gpu_switch_readonly;
            info.wireless_radio_on = probe.wireless_radio_on.map(|v| v == 1);
            if let Some(v) = probe.wireless_radio_on {
                if v != 0 && v != 1 {
                    info.notes.push(format!(
                        "CLEVO_GET.GetRadioStateForWirless 返回非常规值 {v}"
                    ));
                }
            }
        }
        Err(e) => info
            .notes
            .push(format!("CLEVO_GET WMI 只读探测失败（通常需要管理员权限）：{e}")),
    }
    if let Some(mask) = info.feature_mask {
        match info.gpu_switch_supported {
            Some(false) => info.notes.push(format!(
                "GPU 切换（MSHybrid/独显）不受固件支持：BIOS_special_feature_list=0x{mask:08X}，bit20=0；不提供写入接口"
            )),
            Some(true) => info.notes.push(format!(
                "固件声明支持 GPU 切换（BIOS_special_feature_list=0x{mask:08X}，bit20=1）；本模块仅只读，不执行 SetWMI(121,11) 以免重启/黑屏风险"
            )),
            None => {}
        }
        match info.xmp_supported {
            Some(false) => info.notes.push(format!(
                "内存 XMP 不受固件支持：BIOS_special_feature_list=0x{mask:08X}，bit24=0（oem.ini SupportMEMSetting=2 由 BIOS 返回决定）；不提供写入接口"
            )),
            Some(true) => info.notes.push(format!(
                "固件声明支持内存 XMP：BIOS_special_feature_list=0x{mask:08X}，bit24=1；本模块不提供写入接口"
            )),
            None => {}
        }
    }
    info.notes
        .push("飞行模式/无线开关仅提供只读状态，不写入 SystemRadioState，也不调用 AirplaneButton(GetWMI 109)".to_string());
    info
}

/// Read-only GPU switch / MUX capability notes. Returns None when CLEVO_GET WMI is unavailable.
pub fn gpu_switch_info() -> Option<String> {
    let info = clevo_extras_info();
    let mask = info.feature_mask?;
    let supported = info.gpu_switch_supported?;
    let mut text = if supported {
        format!(
            "固件声明支持 MSHybrid/独显切换（BIOS_special_feature_list=0x{mask:08X}，bit20=1）"
        )
    } else {
        format!(
            "固件声明不支持 MSHybrid/独显切换（BIOS_special_feature_list=0x{mask:08X}，bit20=0）"
        )
    };
    if let Some(v) = info.gpu_switch_readonly {
        text.push_str(&format!("；只读查询 Aero(GetWMI 84)={v}"));
    }
    text.push_str("；仅提供只读信息，不提供写入接口（写入路径为 SetWMI(121,11)，存在重启/黑屏风险）");
    Some(text)
}

/// Read-only memory XMP capability notes. Returns None when CLEVO_GET WMI is unavailable.
pub fn xmp_info() -> Option<String> {
    let info = clevo_extras_info();
    let mask = info.feature_mask?;
    let supported = info.xmp_supported?;
    Some(if supported {
        format!(
            "固件声明支持内存 XMP（BIOS_special_feature_list=0x{mask:08X}，bit24=1）；未实现写入，避免猜测 EC/WMI 命令"
        )
    } else {
        format!(
            "本机不支持内存 XMP：BIOS_special_feature_list=0x{mask:08X}，bit24=0；oem.ini SupportMEMSetting=2（由 BIOS 返回决定），HM370 + i7-8750H 平台不支持内存 XMP，未实现写入"
        )
    })
}

/// Read-only airplane mode / wireless radio state. Returns None when neither source is readable.
pub fn radio_state_info() -> Option<String> {
    let registry = radio_registry_state();
    let wmi_radio = probe_clevo_wmi()
        .ok()
        .and_then(|probe| probe.wireless_radio_on);
    if registry.is_none() && wmi_radio.is_none() {
        return None;
    }
    let mut parts: Vec<String> = Vec::new();
    match registry {
        Some(0) => parts.push("飞行模式注册表 SystemRadioState=0（未开启飞行模式）".to_string()),
        Some(v) => parts.push(format!(
            "飞行模式注册表 SystemRadioState={v}（非 0 表示飞行模式开启）"
        )),
        None => parts.push("未能读取 SystemRadioState 注册表值".to_string()),
    }
    match wmi_radio {
        Some(1) => parts.push("CLEVO_GET.GetRadioStateForWirless=1（无线已开启）".to_string()),
        Some(0) => parts.push("CLEVO_GET.GetRadioStateForWirless=0（无线已关闭）".to_string()),
        Some(v) => parts.push(format!("CLEVO_GET.GetRadioStateForWirless={v}")),
        None => parts.push("未能读取 WMI 无线状态（可能需要管理员权限）".to_string()),
    }
    parts.push("仅显示只读状态，不提供写入接口".to_string());
    Some(parts.join("；"))
}
