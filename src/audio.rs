#![allow(dead_code)]
//! Windows Core Audio controls for the default playback endpoint.
//!
//! - Reads default playback device friendly name, id, master volume (0-100%), mute state,
//!   channel count and channel mask, and enumerates active render endpoints via IMMDeviceEnumerator.
//! - Writes only the master volume scalar / mute state of the default playback device, reading
//!   the value back after each write to verify it took effect.
//! - Default playback device switching is NOT implemented: it requires the undocumented
//!   IPolicyConfig COM interface, so this module stays read-only for endpoint selection and
//!   tells the caller to use Windows Sound settings instead.
//! - COM is initialized per call with CoInitializeEx(COINIT_MULTITHREADED); RPC_E_CHANGED_MODE is
//!   tolerated and CoUninitialize is only called when initialization succeeded.

use std::ffi::c_void;

use windows::core::{BSTR, GUID};
use windows::Win32::Foundation::PROPERTYKEY;
use windows::Win32::Media::Audio::Endpoints::IAudioEndpointVolume;
use windows::Win32::Media::Audio::{
    eConsole, eRender, IMMDevice, IMMDeviceCollection, IMMDeviceEnumerator, MMDeviceEnumerator,
    DEVICE_STATE_ACTIVE,
};
use windows::Win32::System::Com::StructuredStorage::PROPVARIANT;
use windows::Win32::System::Com::{
    CoCreateInstance, CoInitializeEx, CoTaskMemFree, CoUninitialize, CLSCTX_ALL,
    COINIT_MULTITHREADED, STGM_READ,
};
use windows::Win32::UI::Shell::PropertiesSystem::IPropertyStore;

/// PKEY_Device_FriendlyName = {a45c254e-df1c-4efd-8020-67d146a850e0}, pid 14.
const PKEY_DEVICE_FRIENDLY_NAME: PROPERTYKEY = PROPERTYKEY {
    fmtid: GUID::from_u128(0xa45c254e_df1c_4efd_8020_67d146a850e0),
    pid: 14,
};

const FALLBACK_DEFAULT_NAME: &str = "默认播放设备";
const FALLBACK_DEVICE_NAME: &str = "未命名播放设备";

#[derive(Debug, Clone, Default, PartialEq)]
pub struct AudioDevice {
    pub id: String,
    pub name: String,
    pub is_default: bool,
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct AudioInfo {
    pub available: bool,
    pub device_name: Option<String>,
    pub device_id: Option<String>,
    pub volume_pct: Option<u8>,
    pub muted: Option<bool>,
    pub channels: Option<u16>,
    pub devices: Vec<AudioDevice>,
    pub notes: Vec<String>,
}

/// Balanced COM init guard. CoUninitialize is called only if CoInitializeEx succeeded
/// (S_OK / S_FALSE); RPC_E_CHANGED_MODE means another apartment mode is already active
/// on this thread and COM is still usable without an extra reference to release.
struct ComGuard {
    should_uninit: bool,
}

impl ComGuard {
    fn init() -> Self {
        let hr = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) };
        Self {
            should_uninit: hr.is_ok(),
        }
    }
}

impl Drop for ComGuard {
    fn drop(&mut self) {
        if self.should_uninit {
            unsafe { CoUninitialize() };
        }
    }
}

fn open_enumerator() -> Result<IMMDeviceEnumerator, String> {
    unsafe {
        CoCreateInstance::<_, IMMDeviceEnumerator>(&MMDeviceEnumerator, None, CLSCTX_ALL)
            .map_err(|e| format!("无法创建音频设备枚举器：{e}"))
    }
}

fn default_render_device(
    enumerator: &IMMDeviceEnumerator,
) -> Result<IMMDevice, String> {
    unsafe {
        enumerator
            .GetDefaultAudioEndpoint(eRender, eConsole)
            .map_err(|e| format!("未找到默认播放设备：{e}"))
    }
}

fn activate_volume(device: &IMMDevice) -> Result<IAudioEndpointVolume, String> {
    unsafe {
        device
            .Activate::<IAudioEndpointVolume>(CLSCTX_ALL, None)
            .map_err(|e| format!("无法访问默认播放设备的音量接口：{e}"))
    }
}

unsafe fn read_device_id(device: &IMMDevice) -> Option<String> {
    let raw = device.GetId().ok()?;
    if raw.is_null() {
        return None;
    }
    let text = raw.to_string().ok();
    CoTaskMemFree(Some(raw.0 as *const c_void));
    let text = text?;
    let text = text.trim().to_string();
    if text.is_empty() {
        None
    } else {
        Some(text)
    }
}

unsafe fn read_friendly_name(device: &IMMDevice) -> Option<String> {
    let store: IPropertyStore = device.OpenPropertyStore(STGM_READ).ok()?;
    let value: PROPVARIANT = store.GetValue(&PKEY_DEVICE_FRIENDLY_NAME).ok()?;
    let bstr = BSTR::try_from(&value).ok()?;
    let name = String::try_from(&bstr).ok()?;
    let name = name.trim().to_string();
    if name.is_empty() {
        None
    } else {
        Some(name)
    }
}

fn scalar_to_pct(scalar: f32) -> u8 {
    if !scalar.is_finite() {
        return 0;
    }
    (scalar.clamp(0.0, 1.0) * 100.0).round().clamp(0.0, 100.0) as u8
}

fn collect_active_devices(
    enumerator: &IMMDeviceEnumerator,
    default_id: Option<&str>,
    info: &mut AudioInfo,
) {
    let collection: IMMDeviceCollection =
        match unsafe { enumerator.EnumAudioEndpoints(eRender, DEVICE_STATE_ACTIVE) } {
            Ok(c) => c,
            Err(e) => {
                info.notes
                    .push(format!("枚举播放设备失败：{e}"));
                return;
            }
        };
    let count = match unsafe { collection.GetCount() } {
        Ok(n) => n,
        Err(e) => {
            info.notes
                .push(format!("读取播放设备数量失败：{e}"));
            return;
        }
    };
    for index in 0..count {
        let device = match unsafe { collection.Item(index) } {
            Ok(d) => d,
            Err(_) => continue,
        };
        let id = unsafe { read_device_id(&device) }.unwrap_or_default();
        let name = unsafe { read_friendly_name(&device) }
            .unwrap_or_else(|| FALLBACK_DEVICE_NAME.to_string());
        let is_default = match default_id {
            Some(default_id) if !id.is_empty() => default_id == id,
            _ => false,
        };
        info.devices.push(AudioDevice {
            id,
            name,
            is_default,
        });
    }
}

pub fn probe() -> AudioInfo {
    refresh()
}

pub fn refresh() -> AudioInfo {
    let mut info = AudioInfo::default();
    let _com = ComGuard::init();

    let enumerator = match open_enumerator() {
        Ok(e) => e,
        Err(err) => {
            info.notes.push(err);
            info.notes
                .push(SWITCH_LIMITATION_NOTE.to_string());
            return info;
        }
    };

    match default_render_device(&enumerator) {
        Ok(device) => {
            let device_id = unsafe { read_device_id(&device) };
            let friendly = unsafe { read_friendly_name(&device) };
            let display_name = friendly.clone().unwrap_or_else(|| FALLBACK_DEFAULT_NAME.to_string());

            info.device_id = device_id.clone();
            info.device_name = Some(display_name.clone());
            if friendly.is_none() {
                info.notes
                    .push("未能读取默认播放设备的友好名称，已使用占位名称。".to_string());
            }

            match activate_volume(&device) {
                Ok(volume) => {
                    info.available = true;
                    match unsafe { volume.GetMasterVolumeLevelScalar() } {
                        Ok(scalar) => info.volume_pct = Some(scalar_to_pct(scalar)),
                        Err(e) => info.notes.push(format!("读取音量失败：{e}")),
                    }
                    match unsafe { volume.GetMute() } {
                        Ok(m) => info.muted = Some(m.as_bool()),
                        Err(e) => info.notes.push(format!("读取静音状态失败：{e}")),
                    }
                    match unsafe { volume.GetChannelCount() } {
                        Ok(c) => info.channels = Some(c.min(u16::MAX as u32) as u16),
                        Err(e) => info.notes.push(format!("读取声道数失败：{e}")),
                    }
                }
                Err(err) => info.notes.push(err),
            }

            info.notes
                .push(format!("默认播放设备：{display_name}"));
        }
        Err(err) => {
            info.notes.push(err);
        }
    }

    let default_id = info.device_id.clone();
    collect_active_devices(&enumerator, default_id.as_deref(), &mut info);

    if !info.available && info.device_id.is_none() && info.devices.is_empty() {
        info.notes
            .push("未检测到可用的播放设备（可能未连接音频输出设备）。".to_string());
    }
    info.notes.push(SWITCH_LIMITATION_NOTE.to_string());
    info
}

const SWITCH_LIMITATION_NOTE: &str =
    "默认播放设备切换暂不支持（需未公开的 IPolicyConfig 接口），请在 Windows 声音设置中手动切换。";

pub fn set_volume(percent: u8) -> Result<(), String> {
    let target_pct = percent.min(100);
    let target = target_pct as f32 / 100.0;
    let _com = ComGuard::init();
    let enumerator = open_enumerator()?;
    let device = default_render_device(&enumerator)?;
    let volume = activate_volume(&device)?;

    unsafe { volume.SetMasterVolumeLevelScalar(target, std::ptr::null()) }
        .map_err(|e| format!("设置音量失败：{e}"))?;

    let actual = unsafe { volume.GetMasterVolumeLevelScalar() }
        .map_err(|e| format!("设置后读取音量失败：{e}"))?;
    if !actual.is_finite() || (actual - target).abs() > 0.0101 {
        return Err(format!(
            "音量设置未生效：期望 {}%，读回 {:.1}%",
            target_pct,
            if actual.is_finite() {
                actual.clamp(0.0, 1.0) * 100.0
            } else {
                0.0
            }
        ));
    }
    Ok(())
}

pub fn set_muted(muted: bool) -> Result<(), String> {
    let _com = ComGuard::init();
    let enumerator = open_enumerator()?;
    let device = default_render_device(&enumerator)?;
    let volume = activate_volume(&device)?;

    unsafe { volume.SetMute(muted, std::ptr::null()) }
        .map_err(|e| format!("设置静音状态失败：{e}"))?;

    let actual = unsafe { volume.GetMute() }
        .map_err(|e| format!("设置后读取静音状态失败：{e}"))?
        .as_bool();
    if actual != muted {
        return Err(format!(
            "静音状态设置未生效：期望 {}，读回 {}",
            if muted { "静音" } else { "取消静音" },
            if actual { "静音" } else { "取消静音" }
        ));
    }
    Ok(())
}

/// Switching the default playback device needs the undocumented IPolicyConfig COM interface;
/// it is intentionally not implemented here (the selectable active devices are still listed
/// in AudioInfo::devices for display).
pub fn set_default_playback(_id: &str) -> Result<(), String> {
    Err("切换默认播放设备暂不支持".to_string())
}
