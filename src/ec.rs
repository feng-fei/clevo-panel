//! Clevo Embedded Controller access for the privileged service.
//!
//! EC RAM reads use PawnIO's signed LpcACPIEC module (ports 0x62/0x66).
//! High-level EC controls use the firmware ACPI-WMI CLEVO_GET class, the same
//! path the original HotkeyService uses. Only fixed, validated requests are
//! exposed: no arbitrary EC address or module can be selected over IPC.

use crate::types::{
    BusDevice, DisplayDevice, EcFanMode, EcPowerMode, EcSnapshot, FanCurve, FanPoint, FanTable,
    GpuDevice, HardwareInventory, MemoryModule,
};
use windows::Win32::System::Power::{GetSystemPowerStatus, SYSTEM_POWER_STATUS};
use std::ffi::c_void;
use std::os::windows::process::CommandExt;
use std::process::{Command, Stdio};
use std::mem::ManuallyDrop;
use std::sync::{Mutex, OnceLock, PoisonError};
use std::time::{Duration, Instant};
use windows::core::{w, BSTR, IUnknown, Interface, PCWSTR};
use windows::Win32::Foundation::{
    CloseHandle, FILETIME, GENERIC_READ, GENERIC_WRITE, HANDLE, HMODULE,
};
use windows::Win32::Storage::FileSystem::{
    CreateFileW, FILE_ATTRIBUTE_NORMAL, FILE_SHARE_DELETE, FILE_SHARE_READ, FILE_SHARE_WRITE,
    OPEN_EXISTING,
};
use windows::Win32::System::Com::{
    CoCreateInstance, CoInitializeEx, CoInitializeSecurity, CoSetProxyBlanket, IDispatch,
    CLSCTX_INPROC_SERVER, COINIT_MULTITHREADED, EOAC_NONE, RPC_C_AUTHN_LEVEL_CALL,
    RPC_C_AUTHN_LEVEL_DEFAULT, RPC_C_IMP_LEVEL_IMPERSONATE,
};
use windows::Win32::System::IO::DeviceIoControl;
use windows::Win32::System::Ole::{
    SafeArrayAccessData, SafeArrayCreateVector, SafeArrayDestroy, SafeArrayGetLBound,
    SafeArrayGetUBound, SafeArrayUnaccessData,
};
use windows::Win32::System::Registry::{
    RegGetValueW, RegSetKeyValueW, HKEY_CURRENT_USER, REG_DWORD, REG_SZ, RRF_RT_REG_DWORD,
    RRF_RT_REG_SZ,
};
use windows::Win32::System::Variant::{
    VARIANT, VARIANT_0, VARIANT_0_0, VARIANT_0_0_0, VARENUM, VT_ARRAY, VT_BOOL, VT_BSTR,
    VT_DISPATCH, VT_I1, VT_I2, VT_I4, VT_I8, VT_TYPEMASK, VT_UI1, VT_UI2, VT_UI4, VT_UI8,
    VT_UNKNOWN, VT_VARIANT,
};
use windows::Win32::System::LibraryLoader::{GetProcAddress, LoadLibraryW};
use windows::Win32::System::Performance::{
    PdhAddEnglishCounterW, PdhCloseQuery, PdhCollectQueryData, PdhGetFormattedCounterValue,
    PdhOpenQueryW, PDH_FMT_COUNTERVALUE, PDH_FMT_DOUBLE, PDH_HCOUNTER, PDH_HQUERY,
};
use windows::Win32::System::Threading::{
    CreateMutexW, GetSystemTimes, ReleaseMutex, WaitForSingleObject,
};
use windows::Win32::System::Wmi::{
    IWbemClassObject, IWbemLocator, IWbemServices, WbemLocator, WBEM_GENERIC_FLAG_TYPE,
};

const LOAD: u32 = (41394 << 16) | (0x821 << 2);
const EXECUTE: u32 = (41394 << 16) | (0x841 << 2);
const MODULE: &[u8] = include_bytes!("../modules/LpcACPIEC.bin");
const MSR_MODULE: &[u8] = include_bytes!("../modules/IntelMSR.bin");

const EC_DATA: u64 = 0x62;
const EC_SC: u64 = 0x66;
const EC_CMD_READ: u64 = 0x80;

const INSTANCE_PATH: &str =
    "CLEVO_GET.InstanceName=\"ACPI\\\\PNP0C14\\\\0_0\"";

static EC_LOCK: Mutex<()> = Mutex::new(());

#[derive(Clone, Copy, Default)]
struct LastApplied {
    power_mode: Option<EcPowerMode>,
    fan_mode: Option<EcFanMode>,
    fan_offset_percent: Option<u8>,
}

static LAST: Mutex<LastApplied> = Mutex::new(LastApplied {
    power_mode: None,
    fan_mode: None,
    fan_offset_percent: None,
});
static KB_SLEEP_SECS: Mutex<u32> = Mutex::new(0);
static SAVED_CURVE: Mutex<Option<(FanCurve, FanCurve)>> = Mutex::new(None);

fn last_applied() -> LastApplied {
    *LAST.lock().unwrap_or_else(PoisonError::into_inner)
}

fn state_file() -> Option<std::path::PathBuf> {
    std::env::var_os("LOCALAPPDATA")
        .map(|p| std::path::PathBuf::from(p).join("ClevoPanel").join("state.txt"))
}

fn encode_curve(curve: &FanCurve) -> String {
    let mut parts = Vec::new();
    for point in curve.points {
        parts.push(point.temp.to_string());
        parts.push(point.duty.to_string());
    }
    parts.join(",")
}

fn decode_curve(text: &str) -> Option<FanCurve> {
    let nums: Vec<u8> = text
        .split(',')
        .map(|s| s.trim().parse::<u8>())
        .collect::<Result<_, _>>()
        .ok()?;
    if nums.len() != 8 {
        return None;
    }
    Some(FanCurve {
        points: std::array::from_fn(|i| FanPoint {
            temp: nums[i * 2],
            duty: nums[i * 2 + 1],
        }),
    })
}

fn persist_state() {
    let Some(path) = state_file() else { return };
    let last = last_applied();
    if let Some(parent) = path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    let power = last.power_mode.map(|m| m.code()).unwrap_or(255);
    let fan = last.fan_mode.map(|m| m.code()).unwrap_or(255);
    let offset = last.fan_offset_percent.unwrap_or(255);
    let kb_sleep = *KB_SLEEP_SECS.lock().unwrap_or_else(PoisonError::into_inner);
    let mut text = format!("power={power}\nfan={fan}\noffset={offset}\nkb_sleep={kb_sleep}\n");
    if let Some((cpu, gpu)) = *SAVED_CURVE.lock().unwrap_or_else(PoisonError::into_inner) {
        text.push_str(&format!("fan_cpu={}\n", encode_curve(&cpu)));
        text.push_str(&format!("fan_gpu={}\n", encode_curve(&gpu)));
    }
    let _ = std::fs::write(path, text);
}

pub fn restore_last() {
    let Some(path) = state_file() else { return };
    let Ok(text) = std::fs::read_to_string(&path) else { return };
    let mut last = LastApplied::default();
    let mut kb_sleep = 0u32;
    let mut cpu_curve: Option<FanCurve> = None;
    let mut gpu_curve: Option<FanCurve> = None;
    for line in text.lines() {
        let Some((k, v)) = line.split_once('=') else { continue };
        let key = k.trim();
        let value = v.trim();
        match key {
            "fan_cpu" => cpu_curve = decode_curve(value),
            "fan_gpu" => gpu_curve = decode_curve(value),
            "kb_sleep" => kb_sleep = value.parse::<u32>().unwrap_or(0),
            _ => {
                let Ok(n) = value.parse::<u8>() else { continue };
                match key {
                    "power" => {
                        last.power_mode = match n {
                            0 => Some(EcPowerMode::Quiet),
                            1 => Some(EcPowerMode::PowerSaving),
                            2 => Some(EcPowerMode::Performance),
                            3 => Some(EcPowerMode::Entertainment),
                            _ => None,
                        };
                    }
                    "fan" => {
                        last.fan_mode = match n {
                            0 => Some(EcFanMode::Auto),
                            1 => Some(EcFanMode::Max),
                            3 => Some(EcFanMode::Silent),
                            5 => Some(EcFanMode::MaxQ),
                            6 => Some(EcFanMode::Custom),
                            _ => None,
                        };
                    }
                    "offset" if n <= 100 => last.fan_offset_percent = Some(n),
                    _ => {}
                }
            }
        }
    }
    *LAST.lock().unwrap_or_else(PoisonError::into_inner) = last;
    *KB_SLEEP_SECS.lock().unwrap_or_else(PoisonError::into_inner) = kb_sleep;
    *SAVED_CURVE.lock().unwrap_or_else(PoisonError::into_inner) = cpu_curve.zip(gpu_curve);
}

fn lock() -> std::sync::MutexGuard<'static, ()> {
    EC_LOCK.lock().unwrap_or_else(PoisonError::into_inner)
}

struct Ec {
    device: HANDLE,
    mutex: HANDLE,
}

impl Drop for Ec {
    fn drop(&mut self) {
        unsafe {
            let _ = ReleaseMutex(self.mutex);
            let _ = CloseHandle(self.mutex);
            let _ = CloseHandle(self.device);
        }
    }
}

impl Ec {
    fn open() -> Result<Self, ()> {
        let device = unsafe {
            CreateFileW(
                w!(r"\\?\GLOBALROOT\Device\PawnIO"),
                GENERIC_READ.0 | GENERIC_WRITE.0,
                FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
                None,
                OPEN_EXISTING,
                FILE_ATTRIBUTE_NORMAL,
                None,
            )
        }
        .map_err(|_| ())?;
        let mut returned = 0u32;
        if unsafe {
            DeviceIoControl(
                device,
                LOAD,
                Some(MODULE.as_ptr().cast()),
                MODULE.len() as u32,
                None,
                0,
                Some(&mut returned),
                None,
            )
        }
        .is_err()
        {
            unsafe {
                let _ = CloseHandle(device);
            }
            return Err(());
        }
        let mutex = match unsafe { CreateMutexW(None, false, w!("Global\\Access_EC")) } {
            Ok(m) => m,
            Err(_) => {
                unsafe {
                    let _ = CloseHandle(device);
                }
                return Err(());
            }
        };
        let wait = unsafe { WaitForSingleObject(mutex, 2000) }.0;
        // WAIT_ABANDONED (128) is returned when a previous owner was killed;
        // this thread still owns the mutex and must keep going.
        if wait != 0 && wait != 128 {
            unsafe {
                let _ = CloseHandle(mutex);
                let _ = CloseHandle(device);
            }
            return Err(());
        }
        Ok(Self { device, mutex })
    }

    fn call(&self, function: &[u8], input: &[u64], output: &mut [u64]) -> Result<(), ()> {
        if function.len() >= 32 || input.len() > 2 || output.len() > 512 {
            return Err(());
        }
        let mut request = [0u64; 8];
        let name =
            unsafe { std::slice::from_raw_parts_mut(request.as_mut_ptr().cast::<u8>(), 32) };
        name[..function.len()].copy_from_slice(function);
        request[4..4 + input.len()].copy_from_slice(input);
        let mut returned = 0u32;
        let result = unsafe {
            DeviceIoControl(
                self.device,
                EXECUTE,
                Some(request.as_ptr().cast()),
                (32 + input.len() * 8) as u32,
                (!output.is_empty()).then_some(output.as_mut_ptr().cast()),
                std::mem::size_of_val(output) as u32,
                Some(&mut returned),
                None,
            )
        };
        if result.is_ok() && returned as usize == std::mem::size_of_val(output) {
            Ok(())
        } else {
            Err(())
        }
    }

    fn pio_read(&self, port: u64) -> Result<u8, ()> {
        let mut out = [0u64];
        self.call(b"ioctl_pio_read", &[port], &mut out)?;
        Ok(out[0] as u8)
    }

    fn pio_write(&self, port: u64, value: u64) -> Result<(), ()> {
        self.call(b"ioctl_pio_write", &[port, value], &mut [])
    }

    fn wait_ibf_clear(&self) -> Result<(), ()> {
        let start = Instant::now();
        while start.elapsed() < Duration::from_millis(150) {
            if self.pio_read(EC_SC)? & 0x02 == 0 {
                return Ok(());
            }
        }
        Err(())
    }

    fn read_once(&self, addr: u8) -> Result<u8, ()> {
        self.wait_ibf_clear()?;
        self.pio_write(EC_SC, EC_CMD_READ)?;
        self.wait_ibf_clear()?;
        self.pio_write(EC_DATA, addr as u64)?;
        self.wait_ibf_clear()?;
        std::thread::sleep(Duration::from_millis(3));
        self.pio_read(EC_DATA)
    }

    /// Majority vote over three reads; retries when a transaction glitches
    /// (the EC occasionally returns the stale data port value 0x90).
    fn read_byte(&self, addr: u8) -> Result<u8, ()> {
        // 0x90 is the stale data-port value this EC returns when a transaction
        // glitches (e.g. right after a WMI command). Never accept it as a result.
        for _ in 0..12 {
            let a = self.read_once(addr).ok().filter(|&v| v != 0x90);
            let b = self.read_once(addr).ok().filter(|&v| v != 0x90);
            let c = self.read_once(addr).ok().filter(|&v| v != 0x90);
            if let (Some(a), Some(b)) = (a, b) {
                if a == b {
                    return Ok(a);
                }
                if let Some(c) = c {
                    if b == c || a == c {
                        return Ok(if b == c { b } else { a });
                    }
                }
            }
            std::thread::sleep(Duration::from_millis(3));
        }
        Err(())
    }

}

const KB_KEY: &str = "Software\\ControlCenter2.0\\LED";
const EC_KEY: &str = "Software\\ControlCenter2.0\\EC";

fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

fn reg_read_dword(subkey: &str, name: &str) -> Option<u32> {
    unsafe {
        let sk = wide(subkey);
        let nm = wide(name);
        let mut value = 0u32;
        let mut size = 4u32;
        let status = RegGetValueW(
            HKEY_CURRENT_USER,
            PCWSTR(sk.as_ptr()),
            PCWSTR(nm.as_ptr()),
            RRF_RT_REG_DWORD,
            None,
            Some((&mut value as *mut u32).cast()),
            Some(&mut size),
        );
        (status.0 == 0).then_some(value)
    }
}

fn reg_set_dword(subkey: &str, name: &str, value: u32) {
    unsafe {
        let sk = wide(subkey);
        let nm = wide(name);
        let _ = RegSetKeyValueW(
            HKEY_CURRENT_USER,
            PCWSTR(sk.as_ptr()),
            PCWSTR(nm.as_ptr()),
            REG_DWORD.0,
            Some((&value as *const u32).cast()),
            4,
        );
    }
}

fn reg_read_sz(subkey: &str, name: &str) -> Option<String> {
    unsafe {
        let sk = wide(subkey);
        let nm = wide(name);
        let mut buf = [0u16; 128];
        let mut size = (buf.len() * 2) as u32;
        let status = RegGetValueW(
            HKEY_CURRENT_USER,
            PCWSTR(sk.as_ptr()),
            PCWSTR(nm.as_ptr()),
            RRF_RT_REG_SZ,
            None,
            Some(buf.as_mut_ptr().cast()),
            Some(&mut size),
        );
        if status.0 != 0 {
            return None;
        }
        let chars = (size as usize / 2).saturating_sub(1).min(buf.len());
        Some(String::from_utf16_lossy(&buf[..chars]))
    }
}

fn reg_set_sz(subkey: &str, name: &str, value: &str) {
    unsafe {
        let sk = wide(subkey);
        let nm = wide(name);
        let data = wide(value);
        let _ = RegSetKeyValueW(
            HKEY_CURRENT_USER,
            PCWSTR(sk.as_ptr()),
            PCWSTR(nm.as_ptr()),
            REG_SZ.0,
            Some(data.as_ptr().cast()),
            (data.len() * 2) as u32,
        );
    }
}

fn parse_rgb_str(text: &str) -> Option<[u8; 3]> {
    let mut parts = text.split('_');
    let r = parts.next()?.trim().parse().ok()?;
    let g = parts.next()?.trim().parse().ok()?;
    let b = parts.next()?.trim().parse().ok()?;
    Some([r, g, b])
}

fn format_rgb(color: [u8; 3]) -> String {
    format!("{}_{}_{}", color[0], color[1], color[2])
}

fn read_kb_registry() -> (u8, u8, [u8; 3], [u8; 3], [u8; 3]) {
    let status = reg_read_dword(KB_KEY, "KBStatus").unwrap_or(1);
    let raw_level = reg_read_dword(KB_KEY, "KBbrightness").unwrap_or(4);
    let level = if status == 0 { 0 } else { raw_level.min(4) as u8 };
    let mode = reg_read_dword(KB_KEY, "KbMode").unwrap_or(1).min(255) as u8;
    let left = reg_read_sz(KB_KEY, "KbLeft")
        .and_then(|s| parse_rgb_str(&s))
        .unwrap_or([0, 0, 255]);
    let mid = reg_read_sz(KB_KEY, "KbMid")
        .and_then(|s| parse_rgb_str(&s))
        .unwrap_or([0, 0, 255]);
    let right = reg_read_sz(KB_KEY, "KbRight")
        .and_then(|s| parse_rgb_str(&s))
        .unwrap_or([0, 0, 255]);
    (level, mode, left, mid, right)
}

fn write_kb_registry(level: u8, mode: u8, left: [u8; 3], mid: [u8; 3], right: [u8; 3]) {
    reg_set_dword(KB_KEY, "KBbrightness", level as u32);
    reg_set_dword(KB_KEY, "KBStatus", if level == 0 { 0 } else { 1 });
    reg_set_dword(KB_KEY, "KbMode", mode as u32);
    reg_set_sz(KB_KEY, "KbLeft", &format_rgb(left));
    reg_set_sz(KB_KEY, "KbMid", &format_rgb(mid));
    reg_set_sz(KB_KEY, "KbRight", &format_rgb(right));
}

fn curve_from_raw(raw: &[u8]) -> FanCurve {
    let mut points = [FanPoint::default(); 4];
    for (i, point) in points.iter_mut().enumerate() {
        *point = FanPoint {
            temp: raw[i * 2],
            duty: ((raw[i * 2 + 1] as f64) / 255.0 * 100.0).round() as u8,
        };
    }
    FanCurve { points }
}

fn parse_fan_table(pkg: &[u8]) -> Option<FanTable> {
    if pkg.len() < 40 {
        return None;
    }
    let fan_count = pkg[12];
    let cpu = curve_from_raw(&pkg[16..24]);
    let gpu = if fan_count >= 2 {
        curve_from_raw(&pkg[24..32])
    } else {
        cpu
    };
    Some(FanTable {
        cpu,
        gpu,
        fan_count,
    })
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

fn variant_to_u64(value: &VARIANT) -> Option<u64> {
    unsafe {
        let vt = value.vt();
        if vt == VT_UI1 {
            return Some(value.Anonymous.Anonymous.Anonymous.bVal as u64);
        }
        if vt == VT_I1 {
            return Some(value.Anonymous.Anonymous.Anonymous.cVal as i64 as u64);
        }
        if vt == VT_UI2 {
            return Some(value.Anonymous.Anonymous.Anonymous.uiVal as u64);
        }
        if vt == VT_I2 {
            return Some(value.Anonymous.Anonymous.Anonymous.iVal as i64 as u64);
        }
        if vt == VT_UI4 {
            return Some(value.Anonymous.Anonymous.Anonymous.ulVal as u64);
        }
        if vt == VT_I4 {
            return Some(value.Anonymous.Anonymous.Anonymous.lVal as i64 as u64);
        }
        if vt == VT_UI8 {
            return Some(value.Anonymous.Anonymous.Anonymous.ullVal);
        }
        if vt == VT_I8 {
            return Some(value.Anonymous.Anonymous.Anonymous.llVal as u64);
        }
        if vt == VT_BOOL {
            return Some((value.Anonymous.Anonymous.Anonymous.boolVal.0 != 0) as u64);
        }
        if vt == VT_BSTR {
            let text = BSTR::try_from(value).ok()?;
            let owned = text.display().to_string();
            let s = owned.trim();
            return s
                .parse::<u64>()
                .ok()
                .or_else(|| s.parse::<i64>().ok().map(|v| v as u64));
        }
        u64::try_from(value).ok()
    }
}

fn variant_to_string(value: &VARIANT) -> Option<String> {
    if value.vt() == VT_BSTR {
        BSTR::try_from(value)
            .ok()
            .map(|text| text.display().to_string())
    } else {
        None
    }
}

fn variant_to_text(value: &VARIANT) -> Option<String> {
    unsafe {
        let vt = value.vt();
        if vt == VT_BSTR {
            return BSTR::try_from(value)
                .ok()
                .map(|text| text.display().to_string());
        }
        if vt == VT_UI2 {
            let code = value.Anonymous.Anonymous.Anonymous.uiVal;
            return char::from_u32(code as u32)
                .filter(|&c| c != '\0')
                .map(|c| c.to_string());
        }
        if (vt & VT_ARRAY).0 == 0 {
            return None;
        }
        let elem_vt = vt & VT_TYPEMASK;
        let psa = value.Anonymous.Anonymous.Anonymous.parray;
        if psa.is_null() {
            return None;
        }
        let lower = SafeArrayGetLBound(psa, 1).ok()?;
        let upper = SafeArrayGetUBound(psa, 1).ok()?;
        if upper < lower {
            return Some(String::new());
        }
        let len = (upper - lower + 1) as usize;
        let mut ptr: *mut c_void = std::ptr::null_mut();
        if SafeArrayAccessData(psa, &mut ptr).is_err() {
            return None;
        }
        let mut out = String::new();
        if elem_vt == VT_UI2 {
            let items = std::slice::from_raw_parts(ptr.cast::<u16>(), len);
            for &code in items {
                if code != 0 {
                    if let Some(ch) = char::from_u32(code as u32) {
                        out.push(ch);
                    }
                }
            }
        } else if elem_vt == VT_UI1 {
            let items = std::slice::from_raw_parts(ptr.cast::<u8>(), len);
            for &byte in items {
                if byte != 0 {
                    out.push(byte as char);
                }
            }
        } else if elem_vt == VT_BSTR {
            let items = std::slice::from_raw_parts(ptr.cast::<BSTR>(), len);
            for item in items {
                out.push_str(&item.display().to_string());
            }
        } else if elem_vt == VT_VARIANT {
            let items = std::slice::from_raw_parts(ptr.cast::<VARIANT>(), len);
            for item in items {
                let ivt = item.vt();
                if ivt == VT_UI2 {
                    let code = item.Anonymous.Anonymous.Anonymous.uiVal;
                    if code != 0 {
                        if let Some(ch) = char::from_u32(code as u32) {
                            out.push(ch);
                        }
                    }
                } else if ivt == VT_BSTR {
                    if let Ok(text) = BSTR::try_from(item) {
                        out.push_str(&text.display().to_string());
                    }
                } else if ivt == VT_UI1 {
                    let byte = item.Anonymous.Anonymous.Anonymous.bVal;
                    if byte != 0 {
                        out.push(byte as char);
                    }
                }
            }
        }
        let _ = SafeArrayUnaccessData(psa);
        Some(out.trim_matches('\0').to_string())
    }
}

fn variant_to_wbem_object(value: &VARIANT) -> Result<IWbemClassObject, ()> {
    unsafe {
        let vt = value.vt();
        if vt == VT_UNKNOWN {
            let unknown = IUnknown::try_from(value).map_err(|_| ())?;
            unknown.cast::<IWbemClassObject>().map_err(|_| ())
        } else if vt == VT_DISPATCH {
            let dispatch = IDispatch::try_from(value).map_err(|_| ())?;
            dispatch.cast::<IWbemClassObject>().map_err(|_| ())
        } else {
            Err(())
        }
    }
}

fn wmi_prop(obj: &IWbemClassObject, name: &str) -> Option<VARIANT> {
    unsafe {
        let mut value = VARIANT::default();
        obj.Get(&BSTR::from(name), 0, &mut value, None, None).ok()?;
        Some(value)
    }
}

fn wmi_u32(obj: &IWbemClassObject, name: &str) -> Option<u32> {
    let value = wmi_prop(obj, name)?;
    variant_to_u32(&value)
}

fn wmi_u64(obj: &IWbemClassObject, name: &str) -> Option<u64> {
    let value = wmi_prop(obj, name)?;
    variant_to_u64(&value)
}

fn wmi_string(obj: &IWbemClassObject, name: &str) -> Option<String> {
    let value = wmi_prop(obj, name)?;
    variant_to_string(&value)
}

fn wmi_text(obj: &IWbemClassObject, name: &str) -> Option<String> {
    let value = wmi_prop(obj, name)?;
    variant_to_text(&value)
}

pub(crate) fn storage_wmi_rows(query: &str) -> Vec<IWbemClassObject> {
    connect_wmi("ROOT\\Microsoft\\Windows\\Storage")
        .ok()
        .and_then(|services| enumerate_wmi(&services, query).ok())
        .unwrap_or_default()
}

pub(crate) fn storage_wmi_text(obj: &IWbemClassObject, name: &str) -> Option<String> {
    wmi_text(obj, name)
}

pub(crate) fn storage_wmi_u32(obj: &IWbemClassObject, name: &str) -> Option<u32> {
    wmi_u32(obj, name)
}

pub(crate) fn storage_wmi_u64(obj: &IWbemClassObject, name: &str) -> Option<u64> {
    wmi_u64(obj, name)
}

fn wbem_u32(obj: &IWbemClassObject, name: &str) -> Option<u32> {
    wmi_u32(obj, name)
}

fn connect_wmi(namespace: &str) -> Result<IWbemServices, ()> {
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
            .map_err(|_| ())?;
        let services = locator
            .ConnectServer(
                &BSTR::from(namespace),
                &BSTR::from(""),
                &BSTR::from(""),
                &BSTR::from(""),
                0,
                &BSTR::from(""),
                None,
            )
            .map_err(|_| ())?;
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
        Ok(services)
    }
}

fn enumerate_wmi(services: &IWbemServices, query: &str) -> Result<Vec<IWbemClassObject>, ()> {
    unsafe {
        let language = BSTR::from("WQL");
        let text = BSTR::from(query);
        let enumerator = services
            .ExecQuery(&language, &text, WBEM_GENERIC_FLAG_TYPE(0), None)
            .map_err(|_| ())?;
        let mut result = Vec::new();
        loop {
            let mut objects: [Option<IWbemClassObject>; 1] = [None];
            let mut returned = 0u32;
            let _ = enumerator.Next(5000, &mut objects, &mut returned);
            if returned == 0 {
                break;
            }
            match objects[0].take() {
                Some(object) => result.push(object),
                None => break,
            }
        }
        Ok(result)
    }
}

static INVENTORY: OnceLock<HardwareInventory> = OnceLock::new();
static CPU_TIMES: Mutex<Option<(u64, u64)>> = Mutex::new(None);

fn cached_inventory() -> HardwareInventory {
    INVENTORY.get_or_init(collect_inventory).clone()
}

fn collect_inventory() -> HardwareInventory {
    let mut inv = HardwareInventory::default();
    let cim = connect_wmi("ROOT\\CIMV2").ok();
    let wmi_ns = connect_wmi("ROOT\\WMI").ok();
    let mut display_mode: Option<(u32, u32, u32)> = None;

    if let Some(services) = &cim {
        if let Ok(rows) = enumerate_wmi(
            services,
            "SELECT Name, NumberOfCores, NumberOfLogicalProcessors, MaxClockSpeed FROM Win32_Processor",
        ) {
            if let Some(row) = rows.first() {
                inv.cpu_name = wmi_string(row, "Name")
                    .map(|s| s.trim().to_string())
                    .unwrap_or_default();
                inv.cpu_cores = wmi_u32(row, "NumberOfCores").unwrap_or(0);
                inv.cpu_threads = wmi_u32(row, "NumberOfLogicalProcessors").unwrap_or(0);
                inv.cpu_max_mhz = wmi_u32(row, "MaxClockSpeed").unwrap_or(0);
            }
        }
        if let Ok(rows) = enumerate_wmi(
            services,
            "SELECT Name, DriverVersion, CurrentHorizontalResolution, CurrentVerticalResolution, CurrentRefreshRate FROM Win32_VideoController",
        ) {
            for row in &rows {
                let name = wmi_string(row, "Name")
                    .map(|s| s.trim().to_string())
                    .unwrap_or_default();
                let driver_version = wmi_string(row, "DriverVersion")
                    .map(|s| s.trim().to_string())
                    .unwrap_or_default();
                let width = wmi_u32(row, "CurrentHorizontalResolution").unwrap_or(0);
                let height = wmi_u32(row, "CurrentVerticalResolution").unwrap_or(0);
                let refresh = wmi_u32(row, "CurrentRefreshRate").unwrap_or(0);
                if display_mode.is_none() && width > 0 && height > 0 {
                    display_mode = Some((width, height, refresh));
                }
                inv.gpus.push(GpuDevice {
                    name,
                    driver_version,
                });
            }
        }
        if let Ok(rows) = enumerate_wmi(
            services,
            "SELECT DeviceLocator, Manufacturer, PartNumber, Capacity, Speed, ConfiguredClockSpeed, ConfiguredVoltage FROM Win32_PhysicalMemory",
        ) {
            for row in &rows {
                let capacity_bytes = wmi_u64(row, "Capacity").unwrap_or(0);
                inv.memory.push(MemoryModule {
                    locator: wmi_string(row, "DeviceLocator")
                        .map(|s| s.trim().to_string())
                        .unwrap_or_default(),
                    manufacturer: wmi_string(row, "Manufacturer")
                        .map(|s| s.trim().to_string())
                        .unwrap_or_default(),
                    part_number: wmi_string(row, "PartNumber")
                        .map(|s| s.trim().to_string())
                        .unwrap_or_default(),
                    capacity_gb: (capacity_bytes / 1_073_741_824).min(u32::MAX as u64) as u32,
                    speed_mts: wmi_u32(row, "Speed").unwrap_or(0),
                    configured_mts: wmi_u32(row, "ConfiguredClockSpeed").unwrap_or(0),
                    configured_voltage_mv: wmi_u32(row, "ConfiguredVoltage").unwrap_or(0),
                });
            }
        }
        if let Ok(rows) = enumerate_wmi(
            services,
            "SELECT Manufacturer, Product FROM Win32_BaseBoard",
        ) {
            if let Some(row) = rows.first() {
                inv.board_manufacturer = wmi_string(row, "Manufacturer")
                    .map(|s| s.trim().to_string())
                    .unwrap_or_default();
                inv.board_product = wmi_string(row, "Product")
                    .map(|s| s.trim().to_string())
                    .unwrap_or_default();
            }
        }
        if let Ok(rows) = enumerate_wmi(services, "SELECT SMBIOSBIOSVersion FROM Win32_BIOS") {
            if let Some(row) = rows.first() {
                inv.bios_version = wmi_string(row, "SMBIOSBIOSVersion")
                    .map(|s| s.trim().to_string())
                    .unwrap_or_default();
            }
        }
        for pattern in ["%VEN_8086&DEV_A323%", "%SYN1220%", "%PNP0C14%"] {
            let query = format!(
                "SELECT Name, PNPDeviceID, Service, Status FROM Win32_PnPEntity WHERE PNPDeviceID LIKE '{pattern}'"
            );
            if let Ok(rows) = enumerate_wmi(services, &query) {
                for row in &rows {
                    let device_id = wmi_string(row, "PNPDeviceID")
                        .map(|s| s.trim().to_string())
                        .unwrap_or_default();
                    if device_id.is_empty()
                        || inv.smbus_devices.iter().any(|d| d.device_id == device_id)
                    {
                        continue;
                    }
                    inv.smbus_devices.push(BusDevice {
                        name: wmi_string(row, "Name")
                            .map(|s| s.trim().to_string())
                            .unwrap_or_default(),
                        device_id,
                        driver: wmi_string(row, "Service")
                            .map(|s| s.trim().to_string())
                            .unwrap_or_default(),
                        status: wmi_string(row, "Status")
                            .map(|s| s.trim().to_string())
                            .unwrap_or_default(),
                    });
                }
            }
        }
    }

    if let Some(services) = &wmi_ns {
        if let Ok(rows) = enumerate_wmi(
            services,
            "SELECT ManufacturerName, ProductCodeID, SerialNumberID, YearOfManufacture, WeekOfManufacture FROM WmiMonitorID",
        ) {
            let (width, height, refresh) = display_mode.unwrap_or((0, 0, 0));
            for row in &rows {
                let manufacturer = wmi_text(row, "ManufacturerName")
                    .map(|s| s.trim().to_string())
                    .unwrap_or_default();
                let product = wmi_text(row, "ProductCodeID")
                    .map(|s| s.trim().to_string())
                    .unwrap_or_default();
                let serial = wmi_text(row, "SerialNumberID")
                    .map(|s| s.trim().to_string())
                    .unwrap_or_default();
                let year = wmi_u32(row, "YearOfManufacture").filter(|&v| v != 0);
                inv.displays.push(DisplayDevice {
                    manufacturer,
                    product,
                    serial,
                    year,
                    width,
                    height,
                    refresh_hz: refresh,
                });
            }
        }
    }
    inv
}

fn filetime_to_u64(value: FILETIME) -> u64 {
    ((value.dwHighDateTime as u64) << 32) | value.dwLowDateTime as u64
}

fn cpu_utilization_pct() -> Option<u8> {
    let mut idle = FILETIME::default();
    let mut kernel = FILETIME::default();
    let mut user = FILETIME::default();
    unsafe {
        GetSystemTimes(
            Some(&mut idle as *mut FILETIME),
            Some(&mut kernel as *mut FILETIME),
            Some(&mut user as *mut FILETIME),
        )
    }
    .ok()?;
    let idle = filetime_to_u64(idle);
    let total = filetime_to_u64(kernel).wrapping_add(filetime_to_u64(user));
    let mut guard = CPU_TIMES.lock().ok()?;
    let pct = (*guard).and_then(|(prev_idle, prev_total)| {
        let total_delta = total.saturating_sub(prev_total);
        let idle_delta = idle.saturating_sub(prev_idle);
        if total_delta == 0 {
            None
        } else {
            let busy = total_delta.saturating_sub(idle_delta);
            Some((busy.saturating_mul(100) / total_delta).min(100) as u8)
        }
    });
    *guard = Some((idle, total));
    pct
}

struct Wmi {
    services: IWbemServices,
    class: Option<IWbemClassObject>,
}

impl Wmi {
    fn open() -> Result<Self, ()> {
        let services = connect_wmi("ROOT\\WMI")?;
        let class = unsafe {
            let mut class: Option<IWbemClassObject> = None;
            let _ = services.GetObject(
                &BSTR::from("CLEVO_GET"),
                WBEM_GENERIC_FLAG_TYPE(0),
                None,
                Some(&mut class),
                None,
            );
            class
        };
        Ok(Self { services, class })
    }

    fn query(&self, query: &str) -> Result<Vec<IWbemClassObject>, ()> {
        enumerate_wmi(&self.services, query)
    }

    fn query_first(&self, query: &str) -> Option<IWbemClassObject> {
        self.query(query).ok()?.into_iter().next()
    }

    fn invoke(&self, method: &str, data: Option<u32>, out_prop: &str) -> Result<Option<u32>, ()> {
        unsafe {
            let class = self.class.as_ref().ok_or(())?;
            let name = BSTR::from(method);
            let mut in_sig: Option<IWbemClassObject> = None;
            let mut out_sig: Option<IWbemClassObject> = None;
            class
                .GetMethod(&name, 0, &mut in_sig, &mut out_sig)
                .map_err(|_| ())?;
            let in_params = match in_sig {
                Some(sig) => {
                    let params = sig.SpawnInstance(0).map_err(|_| ())?;
                    if let Some(value) = data {
                        // The firmware WMI provider is proven with a signed
                        // 32-bit Data value for the low range; values with the
                        // high bit set (SetKBLED subcommands) go through as a
                        // numeric string, the same format HkeyTray uses.
                        let variant = if value <= i32::MAX as u32 {
                            VARIANT::from(value as i32)
                        } else {
                            VARIANT::from(value.to_string().as_str())
                        };
                        params
                            .Put(&BSTR::from("Data"), 0, &variant, 0)
                            .map_err(|_| ())?;
                    }
                    Some(params)
                }
                None => None,
            };
            let path = BSTR::from(INSTANCE_PATH);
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
                .map_err(|_| ())?;
            let Some(out_params) = out_params else {
                return Ok(None);
            };
            let mut value = VARIANT::default();
            out_params
                .Get(&BSTR::from(out_prop), 0, &mut value, None, None)
                .map_err(|_| ())?;
            Ok(variant_to_u32(&value))
        }
    }

    fn invoke_variant(
        &self,
        method: &str,
        in_params: Option<&IWbemClassObject>,
    ) -> Result<Option<IWbemClassObject>, ()> {
        unsafe {
            let name = BSTR::from(method);
            let path = BSTR::from(INSTANCE_PATH);
            let mut out_params: Option<IWbemClassObject> = None;
            self.services
                .ExecMethod(
                    &path,
                    &name,
                    WBEM_GENERIC_FLAG_TYPE(0),
                    None,
                    in_params,
                    Some(&mut out_params),
                    None,
                )
                .map_err(|_| ())?;
            Ok(out_params)
        }
    }

    fn invoke_bytes(
        &self,
        method: &str,
        param_name: &str,
        bytes: &[u8],
        out_prop: &str,
    ) -> Result<Option<u32>, ()> {
        unsafe {
            let class = self.class.as_ref().ok_or(())?;
            let name = BSTR::from(method);
            let mut in_sig: Option<IWbemClassObject> = None;
            let mut out_sig: Option<IWbemClassObject> = None;
            class
                .GetMethod(&name, 0, &mut in_sig, &mut out_sig)
                .map_err(|_| ())?;
            let sig = in_sig.ok_or(())?;
            let params = sig.SpawnInstance(0).map_err(|_| ())?;
            let psa = SafeArrayCreateVector(VT_UI1, 0, bytes.len() as u32);
            if psa.is_null() {
                return Err(());
            }
            let mut ptr: *mut c_void = std::ptr::null_mut();
            if SafeArrayAccessData(psa, &mut ptr).is_err() {
                let _ = SafeArrayDestroy(psa);
                return Err(());
            }
            std::ptr::copy_nonoverlapping(bytes.as_ptr(), ptr.cast::<u8>(), bytes.len());
            let _ = SafeArrayUnaccessData(psa);
            let array_variant = VARIANT {
                Anonymous: VARIANT_0 {
                    Anonymous: ManuallyDrop::new(VARIANT_0_0 {
                        vt: VARENUM(VT_ARRAY.0 | VT_UI1.0),
                        wReserved1: 0,
                        wReserved2: 0,
                        wReserved3: 0,
                        Anonymous: VARIANT_0_0_0 { parray: psa },
                    }),
                },
            };
            params
                .Put(&BSTR::from(param_name), 0, &array_variant, 0)
                .map_err(|_| ())?;
            let out = self.invoke_variant(method, Some(&params))?;
            drop(array_variant);
            let Some(out) = out else { return Ok(None); };
            let mut value = VARIANT::default();
            out.Get(&BSTR::from(out_prop), 0, &mut value, None, None)
                .map_err(|_| ())?;
            Ok(variant_to_u32(&value))
        }
    }

    fn package_read(&self) -> Result<Vec<u8>, ()> {
        unsafe {
            let class = self.class.as_ref().ok_or(())?;
            let mut in_sig: Option<IWbemClassObject> = None;
            let mut out_sig: Option<IWbemClassObject> = None;
            class
                .GetMethod(&BSTR::from("PackageReadEC"), 0, &mut in_sig, &mut out_sig)
                .map_err(|_| ())?;
            let in_params = match in_sig {
                Some(sig) => Some(sig.SpawnInstance(0).map_err(|_| ())?),
                None => None,
            };
            let out = self
                .invoke_variant("PackageReadEC", in_params.as_ref())?
                .ok_or(())?;
            let mut data_var = VARIANT::default();
            out.Get(&BSTR::from("Data"), 0, &mut data_var, None, None)
                .map_err(|_| ())?;
            let data_obj = variant_to_wbem_object(&data_var)?;
            let mut bytes_var = VARIANT::default();
            if data_obj
                .Get(&BSTR::from("Bytes"), 0, &mut bytes_var, None, None)
                .is_err()
            {
                bytes_var = VARIANT::default();
                data_obj
                    .Get(&BSTR::from("bytes"), 0, &mut bytes_var, None, None)
                    .map_err(|_| ())?;
            }
            let inner: &VARIANT_0_0 = &*bytes_var.Anonymous.Anonymous;
            let psa = inner.Anonymous.parray;
            if psa.is_null() {
                return Err(());
            }
            let lower = SafeArrayGetLBound(psa, 1).map_err(|_| ())?;
            let upper = SafeArrayGetUBound(psa, 1).map_err(|_| ())?;
            if upper < lower {
                return Ok(Vec::new());
            }
            let len = (upper - lower + 1) as usize;
            let mut ptr: *mut c_void = std::ptr::null_mut();
            SafeArrayAccessData(psa, &mut ptr).map_err(|_| ())?;
            let result = std::slice::from_raw_parts(ptr.cast::<u8>(), len).to_vec();
            let _ = SafeArrayUnaccessData(psa);
            Ok(result)
        }
    }

    fn package_write(&self, bytes: &[u8]) -> Result<(), ()> {
        self.invoke_bytes("PackageWriteEC", "Bytes", bytes, "Data")
            .map(|_| ())
    }

    fn monitor_brightness(&self) -> Option<u8> {
        let instance = self.query_first("SELECT CurrentBrightness FROM WmiMonitorBrightness")?;
        wbem_u32(&instance, "CurrentBrightness").map(|v| v.min(100) as u8)
    }

    fn set_monitor_brightness(&self, level: u8) -> Result<(), ()> {
        let level = level.min(100);
        // WMI COM's instance-path invocation is unreliable for this root\wmi class
        // (__PATH is empty under this provider), so use the same CIM call that
        // was verified on the target laptop. Never blocks the UI thread because
        // this runs on the EC worker thread.
        let script = format!(
            "$ErrorActionPreference='Stop'; try {{ $m = Get-CimInstance -Namespace root\\wmi -ClassName WmiMonitorBrightnessMethods | Select-Object -First 1; if(-not $m) {{ exit 2 }}; $null = Invoke-CimMethod -InputObject $m -MethodName WmiSetBrightness -Arguments @{{ Timeout = [uint32]0; Brightness = [byte]{level} }}; exit 0 }} catch {{ exit 3 }}"
        );
        let status = Command::new("powershell.exe")
            .args([
                "-NoLogo",
                "-NoProfile",
                "-NonInteractive",
                "-ExecutionPolicy",
                "Bypass",
                "-WindowStyle",
                "Hidden",
                "-Command",
                &script,
            ])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .creation_flags(0x0800_0000)
            .status()
            .map_err(|_| ())?;
        if status.success() {
            Ok(())
        } else {
            Err(())
        }
    }

    fn system_control(&self, subcommand: u8, value: u32) -> Result<(), ()> {
        let data = ((subcommand as u32) << 24) | (value & 0x00FF_FFFF);
        self.invoke("SystemControlFunction", Some(data), "Data1")
            .map(|_| ())
    }
}

fn power_status() -> (Option<bool>, Option<bool>) {
    let mut status = SYSTEM_POWER_STATUS::default();
    if unsafe { GetSystemPowerStatus(&mut status) }.is_err() {
        return (None, None);
    }
    let ac = match status.ACLineStatus {
        0 => Some(false),
        1 => Some(true),
        _ => None,
    };
    let charging = match status.BatteryFlag {
        128 | 255 => None,
        flag => Some(flag & 8 != 0),
    };
    (ac, charging)
}

fn fan_mode_from_ec(byte: u8) -> Option<EcFanMode> {
    match byte {
        0x03 => Some(EcFanMode::Auto),
        0x01 => Some(EcFanMode::Max),
        0x0C => Some(EcFanMode::Silent),
        0x02 | 0x05 => Some(EcFanMode::MaxQ),
        0x10 | 0x11 | 0x1D => Some(EcFanMode::Custom),
        _ => None,
    }
}

struct Msr {
    device: HANDLE,
}

impl Drop for Msr {
    fn drop(&mut self) {
        unsafe {
            let _ = CloseHandle(self.device);
        }
    }
}

impl Msr {
    fn open() -> Option<Self> {
        let device = unsafe {
            CreateFileW(
                w!(r"\\?\GLOBALROOT\Device\PawnIO"),
                GENERIC_READ.0 | GENERIC_WRITE.0,
                FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
                None,
                OPEN_EXISTING,
                FILE_ATTRIBUTE_NORMAL,
                None,
            )
        }
        .ok()?;
        let mut returned = 0u32;
        if unsafe {
            DeviceIoControl(
                device,
                LOAD,
                Some(MSR_MODULE.as_ptr().cast()),
                MSR_MODULE.len() as u32,
                None,
                0,
                Some(&mut returned),
                None,
            )
        }
        .is_err()
        {
            unsafe {
                let _ = CloseHandle(device);
            }
            return None;
        }
        Some(Self { device })
    }

    fn read(&self, register: u32) -> Option<u64> {
        let mut request = [0u64; 8];
        let name = unsafe { std::slice::from_raw_parts_mut(request.as_mut_ptr().cast::<u8>(), 32) };
        name[..14].copy_from_slice(b"ioctl_read_msr");
        request[4] = register as u64;
        let mut output = [0u64; 1];
        let mut returned = 0u32;
        let ok = unsafe {
            DeviceIoControl(
                self.device,
                EXECUTE,
                Some(request.as_ptr().cast()),
                40,
                Some(output.as_mut_ptr().cast()),
                8,
                Some(&mut returned),
                None,
            )
        }
        .is_ok();
        (ok && returned == 8).then_some(output[0])
    }
}

static CPU_ENERGY: Mutex<Option<(u32, Instant)>> = Mutex::new(None);
static PDH_QUERY: Mutex<Option<(usize, usize)>> = Mutex::new(None);

fn cpu_model() -> Option<u32> {
    let info = unsafe { std::arch::x86_64::__cpuid(1) };
    let family = ((info.eax >> 8) & 0xF) + ((info.eax >> 20) & 0xFF);
    if family != 6 {
        return None;
    }
    Some(((info.eax >> 4) & 0xF) | (((info.eax >> 16) & 0xF) << 4))
}

fn cpu_frequency_mhz() -> Option<f32> {
    let mut guard = PDH_QUERY.lock().ok()?;
    if guard.is_none() {
        let mut query = PDH_HQUERY::default();
        if unsafe { PdhOpenQueryW(PCWSTR::null(), 0, &mut query) } != 0 {
            return None;
        }
        let mut counter = PDH_HCOUNTER::default();
        let path = w!("\\Processor Information(_Total)\\% Processor Performance");
        if unsafe { PdhAddEnglishCounterW(query, path, 0, &mut counter) } != 0 {
            unsafe {
                let _ = PdhCloseQuery(query);
            }
            return None;
        }
        let _ = unsafe { PdhCollectQueryData(query) };
        *guard = Some((query.0 as usize, counter.0 as usize));
        return None;
    }
    let &(q, c) = guard.as_ref()?;
    let query = PDH_HQUERY(q as *mut c_void);
    let counter = PDH_HCOUNTER(c as *mut c_void);
    if unsafe { PdhCollectQueryData(query) } != 0 {
        return None;
    }
    let mut value = PDH_FMT_COUNTERVALUE::default();
    if unsafe { PdhGetFormattedCounterValue(counter, PDH_FMT_DOUBLE, None, &mut value) } != 0
        || value.CStatus != 0
    {
        return None;
    }
    let pct = unsafe { value.Anonymous.doubleValue } as f32;
    let mhz = 2208.0 * pct / 100.0;
    (100.0..6000.0).contains(&mhz).then_some(mhz)
}

fn cpu_msr_telemetry() -> (Option<f32>, Option<f32>) {
    let Some(msr) = Msr::open() else {
        return (None, None);
    };
    let voltage = msr.read(0x198).and_then(|status| {
        let model = cpu_model()?;
        if !matches!(
            model,
            0x3c | 0x3f | 0x45 | 0x46 | 0x3d | 0x47 | 0x4f | 0x56 | 0x4e | 0x5e | 0x8e | 0x9e
                | 0x66 | 0x7d | 0x7e | 0x8c | 0x8d | 0xa5 | 0xa6 | 0xa7 | 0x97 | 0x9a
        ) {
            return None;
        }
        let vid = ((status >> 32) & 0xFFFF) as f64 / 8192.0;
        (0.1..=2.0).contains(&vid).then_some(vid as f32)
    });
    let power = (|| {
        let unit = msr.read(0x606)?;
        let energy_exp = ((unit >> 8) & 0x1F) as i32;
        let energy_unit = 2f64.powi(-energy_exp);
        let raw = (msr.read(0x611)? & 0xFFFF_FFFF) as u32;
        let now = Instant::now();
        let mut state = CPU_ENERGY.lock().ok()?;
        let watts = (*state)
            .and_then(|(previous, at)| {
                let seconds = now.duration_since(at).as_secs_f64();
                (seconds > 0.2 && seconds < 65.0).then(|| {
                    let delta = raw.wrapping_sub(previous) as f64;
                    delta * energy_unit / seconds
                })
            })
            .filter(|w| (0.0..2000.0).contains(w))
            .map(|w| w as f32);
        *state = Some((raw, now));
        watts
    })();
    (power, voltage)
}

#[repr(C)]
struct NvmlUtilization {
    gpu: u32,
    memory: u32,
}

struct NvmlApi {
    get_handle: unsafe extern "system" fn(u32, *mut *mut c_void) -> i32,
    get_temp: unsafe extern "system" fn(*mut c_void, i32, *mut u32) -> i32,
    get_clock: unsafe extern "system" fn(*mut c_void, i32, *mut u32) -> i32,
    get_power: unsafe extern "system" fn(*mut c_void, *mut u32) -> i32,
    get_util: unsafe extern "system" fn(*mut c_void, *mut NvmlUtilization) -> i32,
}

unsafe fn nvml_symbol<T: Copy>(library: HMODULE, name: windows::core::PCSTR) -> Option<T> {
    let symbol = GetProcAddress(library, name)?;
    Some(std::mem::transmute_copy(&symbol))
}

fn nvml_api() -> Option<&'static NvmlApi> {
    static API: OnceLock<Option<NvmlApi>> = OnceLock::new();
    API.get_or_init(|| unsafe {
        let library = LoadLibraryW(w!("nvml.dll")).ok()?;
        let init: unsafe extern "system" fn() -> i32 =
            nvml_symbol(library, windows::core::s!("nvmlInit_v2"))?;
        if init() != 0 {
            return None;
        }
        Some(NvmlApi {
            get_handle: nvml_symbol(library, windows::core::s!("nvmlDeviceGetHandleByIndex_v2"))?,
            get_temp: nvml_symbol(library, windows::core::s!("nvmlDeviceGetTemperature"))?,
            get_clock: nvml_symbol(library, windows::core::s!("nvmlDeviceGetClockInfo"))?,
            get_power: nvml_symbol(library, windows::core::s!("nvmlDeviceGetPowerUsage"))?,
            get_util: nvml_symbol(library, windows::core::s!("nvmlDeviceGetUtilizationRates"))?,
        })
    })
    .as_ref()
}

// --- NVAPI private Pascal core-voltage query --------------------------------

type NvapiQueryInterface = unsafe extern "system" fn(u32) -> *const c_void;
type NvapiStatusFn = unsafe extern "system" fn() -> i32;
type NvapiEnumPhysicalGpus =
    unsafe extern "system" fn(*mut *mut c_void, *mut u32) -> i32;
type NvapiGetCurrentVoltage =
    unsafe extern "system" fn(*mut c_void, *mut NvapiVoltageStatus) -> i32;

/// NVAPI private structure used by NvAPI_GPU_GetCurrentVoltage (Pascal only).
/// 76 bytes: version/flags + 8 reserved u32 + voltage in microvolts + 8 tail u32.
#[repr(C)]
#[derive(Clone, Copy, Default)]
struct NvapiVoltageStatus {
    version: u32,
    flags: u32,
    reserved: [u32; 8],
    value_uv: u32,
    tail: [u32; 8],
}
const _: () = assert!(std::mem::size_of::<NvapiVoltageStatus>() == 76);

struct NvapiVoltage {
    get_voltage: NvapiGetCurrentVoltage,
    handle: usize,
}

fn nvapi_voltage_api() -> Option<&'static NvapiVoltage> {
    static API: OnceLock<Option<NvapiVoltage>> = OnceLock::new();
    API.get_or_init(|| unsafe {
        let library = LoadLibraryW(w!("nvapi64.dll")).ok()?;
        let query: NvapiQueryInterface =
            nvml_symbol(library, windows::core::s!("nvapi_QueryInterface"))?;
        let init_ptr = query(0x0150_E828); // NvAPI_Initialize
        if init_ptr.is_null() {
            return None;
        }
        let init: NvapiStatusFn = std::mem::transmute(init_ptr);
        if init() != 0 {
            return None;
        }
        let enum_ptr = query(0xE5AC_921F); // NvAPI_EnumPhysicalGPUs
        if enum_ptr.is_null() {
            return None;
        }
        let enum_gpus: NvapiEnumPhysicalGpus = std::mem::transmute(enum_ptr);
        let mut handles = [std::ptr::null_mut::<c_void>(); 64];
        let mut count: u32 = 0;
        if enum_gpus(handles.as_mut_ptr(), &mut count) != 0
            || count == 0
            || handles[0].is_null()
        {
            return None;
        }
        let get_ptr = query(0x465F_9BCF); // NvAPI_GPU_GetCurrentVoltage (Pascal)
        if get_ptr.is_null() {
            return None;
        }
        let get_voltage: NvapiGetCurrentVoltage = std::mem::transmute(get_ptr);
        Some(NvapiVoltage {
            get_voltage,
            handle: handles[0] as usize,
        })
    })
    .as_ref()
}

fn nvapi_gpu_voltage_v() -> Option<f32> {
    let api = nvapi_voltage_api()?;
    let mut status = NvapiVoltageStatus {
        version: (1 << 16) | std::mem::size_of::<NvapiVoltageStatus>() as u32,
        ..NvapiVoltageStatus::default()
    };
    let rc = unsafe { (api.get_voltage)(api.handle as *mut c_void, &mut status) };
    if rc != 0 || status.value_uv == 0 || status.value_uv > 3_000_000 {
        return None;
    }
    Some(status.value_uv as f32 / 1_000_000.0)
}

fn gpu_status() -> (Option<u32>, Option<u32>, Option<u32>, Option<f32>, Option<u32>, Option<f32>) {
    let Some(api) = nvml_api() else {
        return (None, None, None, None, None, None);
    };
    unsafe {
        let mut device: *mut c_void = std::ptr::null_mut();
        if (api.get_handle)(0, &mut device) != 0 || device.is_null() {
            return (None, None, None, None, None, None);
        }
        let mut temp = 0u32;
        let temp = ((api.get_temp)(device, 0, &mut temp) == 0).then_some(temp);
        let mut freq = 0u32;
        let freq = ((api.get_clock)(device, 0, &mut freq) == 0).then_some(freq);
        let mut mem_freq = 0u32;
        let mem_freq = ((api.get_clock)(device, 2, &mut mem_freq) == 0).then_some(mem_freq);
        let mut milliwatts = 0u32;
        let power = ((api.get_power)(device, &mut milliwatts) == 0)
            .then_some(milliwatts as f32 / 1000.0);
        let mut utilization = NvmlUtilization { gpu: 0, memory: 0 };
        let util = ((api.get_util)(device, &mut utilization) == 0).then_some(utilization.gpu);
        let voltage = nvapi_gpu_voltage_v();
        (temp, freq, mem_freq, power, util, voltage)
    }
}

struct EcCache<'a> {
    ec: &'a Ec,
    values: Vec<(u8, Option<u8>)>,
}

impl<'a> EcCache<'a> {
    fn new(ec: &'a Ec) -> Self {
        Self {
            ec,
            values: Vec::new(),
        }
    }

    fn read(&mut self, addr: u8) -> Result<u8, ()> {
        if let Some(&(_, value)) = self.values.iter().find(|&&(a, _)| a == addr) {
            return value.ok_or(());
        }
        match self.ec.read_byte(addr) {
            Ok(value) => {
                self.values.push((addr, Some(value)));
                Ok(value)
            }
            Err(()) => {
                self.values.push((addr, None));
                Err(())
            }
        }
    }

    /// Reads an EC temperature/byte with a few retries.  The EC data port on
    /// this board occasionally returns the stale value 0x90 (144) under load,
    /// so out-of-range values (> 115 C) are retried and finally treated as
    /// unavailable instead of being displayed as a real temperature.
    fn read_valid_temp(&mut self, addr: u8) -> Option<u8> {
        for attempt in 0..3 {
            self.values.retain(|&(a, _)| a != addr);
            match self.ec.read_byte(addr) {
                Ok(v) if (1..=115).contains(&v) => {
                    self.values.push((addr, Some(v)));
                    return Some(v);
                }
                _ => {
                    if attempt < 2 {
                        std::thread::sleep(Duration::from_millis(2));
                    }
                }
            }
        }
        self.values.push((addr, None));
        None
    }

    fn read_ascii(&mut self, start: u8, len: u8) -> Option<String> {
        let end = start.saturating_add(len);
        for _ in 0..4 {
            let mut out = String::new();
            let mut ok = true;
            for addr in start..end {
                match self.read(addr) {
                    Ok(0) => break,
                    Ok(b) if (0x20..=0x7E).contains(&b) => out.push(b as char),
                    _ => {
                        ok = false;
                        break;
                    }
                }
            }
            let trimmed = out.trim().to_string();
            // A short fragment like "GE" means a mid-string EC glitch; retry.
            if ok && trimmed.len() >= 3 {
                return Some(trimmed);
            }
            self.values.retain(|&(a, _)| a < start || a >= end);
        }
        None
    }

    fn read_known(&mut self) -> Vec<(u8, u8)> {
        let mut addrs: Vec<u8> = vec![0x07, 0x32, 0x33, 0x38];
        addrs.extend(0x52u8..=0x59);
        addrs.extend(0x5Eu8..=0x65);
        addrs.extend([0xCE, 0xCF, 0xD0, 0xD1, 0xD2, 0xD3, 0xE0, 0xE1]);
        for addr in addrs {
            let _ = self.read(addr);
        }
        let mut regs: Vec<(u8, u8)> = self
            .values
            .iter()
            .filter_map(|&(addr, value)| value.map(|v| (addr, v)))
            .collect();
        regs.sort_by_key(|&(addr, _)| addr);
        regs.dedup_by_key(|&mut (addr, _)| addr);
        regs
    }
}

fn read_ec_snapshot(ec: &Ec) -> Result<EcSnapshot, ()> {
    let mut cache = EcCache::new(ec);
    let cpu_temp = cache.read_valid_temp(0x07);
    let cpu_duty_raw = cache.read(0xCE).ok();
    let gpu_duty_raw = cache.read(0xCF).ok();
    let cpu_tach = match (cache.read(0xD0), cache.read(0xD1)) {
        (Ok(hi), Ok(lo)) => Some(u16::from_be_bytes([hi, lo])),
        _ => None,
    };
    let gpu_tach = match (cache.read(0xD2), cache.read(0xD3)) {
        (Ok(hi), Ok(lo)) => Some(u16::from_be_bytes([hi, lo])),
        _ => None,
    };
    let fan_mode_byte = cache.read(0xE0).ok();
    let battery_percent = cache.read(0x38).ok().filter(|&p| p <= 100);
    let battery_voltage_mv = match (cache.read(0x32), cache.read(0x33)) {
        (Ok(lo), Ok(hi)) => {
            let mv = u16::from_le_bytes([lo, hi]);
            (5_000..=25_000).contains(&mv).then_some(mv)
        }
        _ => None,
    };
    let battery_model = cache.read_ascii(0x52, 8);
    let battery_chemistry = cache.read_ascii(0x5E, 8);
    let ec_registers = cache.read_known();
    let rpm = |raw: u16| (raw > 0).then(|| (2_156_220u32 / raw as u32).min(20_000));
    let duty = |raw: Option<u8>| raw.map(|v| ((v as u32 * 100 + 127) / 255) as u8);
    Ok(EcSnapshot {
        available: true,
        cpu_temp_c: cpu_temp,
        cpu_fan_rpm: cpu_tach.and_then(rpm),
        gpu_fan_rpm: gpu_tach.and_then(rpm),
        cpu_fan_duty: duty(cpu_duty_raw),
        gpu_fan_duty: duty(gpu_duty_raw),
        fan_mode_byte,
        battery_model,
        battery_chemistry,
        kb_brightness: None,
        power_mode: None,
        fan_mode: fan_mode_from_ec(fan_mode_byte.unwrap_or(0xFF)),
        fan_offset_percent: None,
        battery_percent,
        battery_voltage_mv,
        ac_online: None,
        battery_charging: None,
        battery_remaining_mwh: None,
        battery_full_mwh: None,
        battery_design_mwh: None,
        battery_design_mah: None,
        battery_cycle_count: None,
        battery_charge_rate_mw: None,
        battery_discharge_rate_mw: None,
        charge_limit_enabled: None,
        charge_limit_start: None,
        charge_limit_stop: None,
        cpu_freq_mhz: None,
        cpu_power_w: None,
        cpu_voltage_v: None,
        cpu_util_pct: None,
        mem_total_mb: None,
        mem_used_pct: None,
        gpu_temp_c: None,
        gpu_freq_mhz: None,
        gpu_mem_freq_mhz: None,
        gpu_power_w: None,
        gpu_util_pct: None,
        gpu_voltage_v: None,
        fan_table: None,
        fan_custom: None,
        brightness_pct: None,
        touchpad_on: None,
        camera_on: None,
        left_win_disabled: None,
        wifi_on: None,
        kb_level: None,
        kb_mode: None,
        kb_left: None,
        kb_mid: None,
        kb_right: None,
        kb_sleep_secs: None,
        ec_registers,
        inventory: HardwareInventory::default(),
    })
}

pub fn snapshot() -> EcSnapshot {
    let _guard = lock();
    let mut snapshot = match Ec::open() {
        Ok(ec) => read_ec_snapshot(&ec).unwrap_or_else(|_| EcSnapshot {
            available: true,
            ..Default::default()
        }),
        Err(()) => EcSnapshot::default(),
    };
    let (ac, charging) = power_status();
    snapshot.ac_online = ac;
    snapshot.battery_charging = charging;

    let (kb_level, kb_mode, kb_left, kb_mid, kb_right) = read_kb_registry();
    snapshot.kb_level = Some(kb_level);
    snapshot.kb_mode = Some(kb_mode);
    snapshot.kb_left = Some(kb_left);
    snapshot.kb_mid = Some(kb_mid);
    snapshot.kb_right = Some(kb_right);
    snapshot.kb_brightness = Some(kb_level as u32);
    snapshot.kb_sleep_secs = Some(*KB_SLEEP_SECS.lock().unwrap_or_else(PoisonError::into_inner));
    snapshot.left_win_disabled = reg_read_dword("Software\\ControlCenter2.0", "LeftWinKey")
        .map(|v| v != 0);

    let wmi = Wmi::open().ok();
    if let Some(wmi) = &wmi {
        snapshot.brightness_pct = wmi.monitor_brightness();
        if let Ok(rows) = wmi.query("SELECT FullChargedCapacity FROM BatteryFullChargedCapacity") {
            if let Some(row) = rows.first() {
                snapshot.battery_full_mwh = wmi_u32(row, "FullChargedCapacity");
            }
        }
        if let Ok(rows) = wmi.query("SELECT CycleCount FROM BatteryCycleCount") {
            if let Some(row) = rows.first() {
                snapshot.battery_cycle_count = wmi_u32(row, "CycleCount");
            }
        }
        let mut status_voltage_mv: Option<u32> = None;
        if let Ok(rows) = wmi.query("SELECT * FROM BatteryStatus") {
            if let Some(row) = rows.first() {
                snapshot.battery_remaining_mwh = wmi_u32(row, "RemainingCapacity");
                status_voltage_mv = wmi_u32(row, "Voltage").filter(|&v| v > 0);
                if let Some(rate) = wmi_u32(row, "ChargeRate").filter(|&v| v > 0) {
                    snapshot.battery_charge_rate_mw = Some(rate);
                }
                if let Some(rate) = wmi_u32(row, "DischargeRate").filter(|&v| v > 0) {
                    snapshot.battery_discharge_rate_mw = Some(rate);
                }
            }
        }
        if let Ok(Some(mah)) = wmi.invoke("GetBatteryDesignCpacity", None, "Data") {
            snapshot.battery_design_mah = Some(mah);
            let voltage_mv = snapshot
                .battery_voltage_mv
                .map(|v| v as u32)
                .or(status_voltage_mv);
            if let Some(mv) = voltage_mv {
                snapshot.battery_design_mwh = Some(mah.saturating_mul(mv) / 1000);
            }
        }
        if let Ok(Some(raw)) = wmi.invoke("GetChargingStatus", None, "Data") {
            if let Some((enabled, start, stop)) = decode_charge_status(raw) {
                snapshot.charge_limit_enabled = Some(enabled);
                snapshot.charge_limit_start = Some(start);
                snapshot.charge_limit_stop = Some(stop);
            }
        }
    }

    if let Ok(services) = connect_wmi("ROOT\\CIMV2") {
        if let Ok(rows) = enumerate_wmi(
            &services,
            "SELECT TotalVisibleMemorySize, FreePhysicalMemory FROM Win32_OperatingSystem",
        ) {
            if let Some(row) = rows.first() {
                let total_kb = wmi_u64(row, "TotalVisibleMemorySize").unwrap_or(0);
                let free_kb = wmi_u64(row, "FreePhysicalMemory").unwrap_or(0);
                if total_kb > 0 {
                    snapshot.mem_total_mb = Some(total_kb / 1024);
                    let used_kb = total_kb.saturating_sub(free_kb);
                    let pct = used_kb
                        .saturating_mul(100)
                        .saturating_add(total_kb / 2)
                        / total_kb;
                    snapshot.mem_used_pct = Some(pct.min(100) as u8);
                }
            }
        }
    }
    snapshot.cpu_util_pct = cpu_utilization_pct();

    if snapshot.available {
        if let Some(wmi) = &wmi {
            if let Ok(Some(v)) = wmi.invoke("GetTouchPadState", None, "Data") {
                snapshot.touchpad_on = Some(v != 0);
            }
            if let Ok(Some(v)) = wmi.invoke("GetPowerStateForCamera", None, "Data") {
                snapshot.camera_on = Some(v != 0);
            }
            if let Ok(Some(v)) = wmi.invoke("GetRadioStateForWirless", None, "Data") {
                snapshot.wifi_on = Some(v != 0);
            }
            if let Ok(pkg) = wmi.package_read() {
                let table = parse_fan_table(&pkg);
                snapshot.fan_table = table;
                if let Some((cpu, gpu)) = *SAVED_CURVE
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner)
                {
                    snapshot.fan_custom = Some(FanTable {
                        cpu,
                        gpu,
                        fan_count: table.map(|t| t.fan_count).unwrap_or(2),
                    });
                }
            }
        }
        let last = last_applied();
        snapshot.power_mode = last.power_mode;
        // EC 0xE0 occasionally returns transient/glitch bytes that map to the
        // wrong fan mode (making the UI jump between Auto and MAX-Q). Treat the
        // last explicitly-applied / restored mode as authoritative; only seed
        // it from the EC reading on the very first run when no saved state exists.
        match last.fan_mode {
            Some(mode) => snapshot.fan_mode = Some(mode),
            None => {
                if let Some(observed) = snapshot.fan_mode {
                    LAST.lock().unwrap_or_else(PoisonError::into_inner).fan_mode = Some(observed);
                }
            }
        }
        snapshot.fan_offset_percent = last.fan_offset_percent;
    }
    snapshot.cpu_freq_mhz = cpu_frequency_mhz();
    let (cpu_power_w, cpu_voltage_v) = cpu_msr_telemetry();
    snapshot.cpu_power_w = cpu_power_w;
    snapshot.cpu_voltage_v = cpu_voltage_v;
    let (gpu_temp_c, gpu_freq_mhz, gpu_mem_freq_mhz, gpu_power_w, gpu_util_pct, gpu_voltage_v) =
        gpu_status();
    snapshot.gpu_temp_c = gpu_temp_c;
    snapshot.gpu_freq_mhz = gpu_freq_mhz;
    snapshot.gpu_mem_freq_mhz = gpu_mem_freq_mhz;
    snapshot.gpu_power_w = gpu_power_w;
    snapshot.gpu_util_pct = gpu_util_pct;
    snapshot.gpu_voltage_v = gpu_voltage_v;
    snapshot.inventory = cached_inventory();
    snapshot
}

fn decode_charge_status(raw: u32) -> Option<(bool, u8, u8)> {
    let enabled = raw & 1 != 0;
    let start = ((raw >> 8) & 0xFF) as u8;
    let stop = ((raw >> 16) & 0xFF) as u8;
    (start > 0 && stop > 0 && start < stop).then_some((enabled, start, stop))
}

/// Configure Clevo FlexiCharger battery charge thresholds through CLEVO_GET.
/// Writes thresholds (TalkECTime subcommand 0x06) followed by the enable
/// status (subcommand 0x05, which triggers the EC save), then reads back.
pub fn set_charge_limit(enabled: bool, start: u8, stop: u8) -> Result<(), String> {
    if start == 0 || stop == 0 {
        return Err("起充和停充阈值必须大于 0%".to_string());
    }
    if start > 100 || stop > 100 {
        return Err("起充和停充阈值不能超过 100%".to_string());
    }
    if start >= stop {
        return Err("起充阈值必须小于停充阈值".to_string());
    }
    let _guard = lock();
    let wmi = Wmi::open()
        .map_err(|_| "无法打开 WMI 控制接口（需要管理员权限与 CLEVO_GET）".to_string())?;

    let threshold_data = (0x06u32 << 24) | (start as u32) | ((stop as u32) << 8);
    let reply = wmi
        .invoke("TalkECTime", Some(threshold_data), "Data1")
        .map_err(|_| "写入充电阈值失败（TalkECTime）".to_string())?;
    if reply != Some(118) {
        return Err(format!(
            "EC 拒绝写入充电阈值（返回 {}）",
            reply
                .map(|v| v.to_string())
                .unwrap_or_else(|| "无响应".to_string())
        ));
    }
    std::thread::sleep(Duration::from_millis(150));

    let status_data = (0x05u32 << 24) | (enabled as u32);
    let reply = wmi
        .invoke("TalkECTime", Some(status_data), "Data1")
        .map_err(|_| "写入充电限制开关失败（TalkECTime）".to_string())?;
    if reply != Some(118) {
        return Err(format!(
            "EC 拒绝写入充电限制开关（返回 {}）",
            reply
                .map(|v| v.to_string())
                .unwrap_or_else(|| "无响应".to_string())
        ));
    }
    std::thread::sleep(Duration::from_millis(250));

    let raw = wmi
        .invoke("GetChargingStatus", None, "Data")
        .map_err(|_| "读取充电阈值回执失败".to_string())?
        .ok_or_else(|| "EC 未返回充电状态".to_string())?;
    let (actual_enabled, actual_start, actual_stop) = decode_charge_status(raw)
        .ok_or_else(|| format!("EC 返回无效的充电状态（原始值 {raw}）"))?;
    if actual_enabled != enabled || actual_start != start || actual_stop != stop {
        return Err(format!(
            "充电阈值校验失败：期望 {}起充 {start}% / 停充 {stop}%，实际 {}起充 {actual_start}% / 停充 {actual_stop}%",
            if enabled { "已启用，" } else { "未限制，" },
            if actual_enabled { "已启用，" } else { "未限制，" }
        ));
    }
    Ok(())
}

pub fn set_power_mode(mode: EcPowerMode) -> Result<(), String> {
    let _guard = lock();
    let wmi = Wmi::open().map_err(|_| "WMI control failed".to_string())?;
    wmi.system_control(25, mode.code() as u32)
        .map_err(|_| "WMI control failed".to_string())?;
    LAST.lock().unwrap_or_else(PoisonError::into_inner).power_mode = Some(mode);
    persist_state();
    Ok(())
}

pub fn set_fan_mode(mode: EcFanMode) -> Result<(), String> {
    if mode == EcFanMode::Custom {
        return Err("自定义模式请通过应用曲线切换".to_string());
    }
    let _guard = lock();
    let wmi = Wmi::open().map_err(|_| "WMI control failed".to_string())?;
    wmi.system_control(1, mode.code() as u32)
        .map_err(|_| "WMI control failed".to_string())?;
    LAST.lock().unwrap_or_else(PoisonError::into_inner).fan_mode = Some(mode);
    persist_state();
    Ok(())
}

pub fn set_fan_offset(percent: u8) -> Result<(), String> {
    if percent > 100 {
        return Err("fan offset out of range".to_string());
    }
    let _guard = lock();
    let wmi = Wmi::open().map_err(|_| "WMI control failed".to_string())?;
    let raw = ((percent as f64) * 255.0 / 100.0).round() as u32;
    wmi.system_control(14, raw)
        .map_err(|_| "WMI control failed".to_string())?;
    LAST.lock()
        .unwrap_or_else(PoisonError::into_inner)
        .fan_offset_percent = Some(percent);
    persist_state();
    Ok(())
}

fn raw_from_percent(duty: u8) -> u8 {
    ((duty as f64) * 2.55) as u8
}

fn validate_fan_curve(curve: &FanCurve) -> Result<(), String> {
    let points = curve.points;
    for window in points.windows(2) {
        if window[1].temp <= window[0].temp {
            return Err("温度点必须严格递增".to_string());
        }
    }
    for point in points {
        if point.duty > 100 {
            return Err("占空比超出范围".to_string());
        }
    }
    Ok(())
}

fn write_fan_package(buf: &mut [u8], fan: usize, raw: &[u8; 8]) {
    let base = 2 + fan * 4;
    buf[base] = raw[2];
    buf[base + 1] = raw[3];
    buf[base + 2] = raw[4];
    buf[base + 3] = raw[5];
    let pct = |v: u8| (v as f64 / 255.0 * 100.0).round();
    let slope = |d1: u8, t1: u8, d2: u8, t2: u8| -> i32 {
        if t2 <= t1 {
            0
        } else {
            (((pct(d2) - pct(d1)) / (t2 as f64 - t1 as f64)) * 2.55 * 16.0).round() as i32
        }
    };
    let slopes = [
        slope(raw[1], raw[0], raw[3], raw[2]),
        slope(raw[3], raw[2], raw[5], raw[4]),
        slope(raw[5], raw[4], raw[7], raw[6]),
    ];
    let base_r = 14 + fan * 6;
    for (k, value) in slopes.iter().enumerate() {
        let u = *value as u16;
        buf[base_r + 2 * k] = (u >> 8) as u8;
        buf[base_r + 2 * k + 1] = (u & 0xFF) as u8;
    }
}

pub fn set_fan_curve(cpu: FanCurve, gpu: FanCurve) -> Result<(), String> {
    let _guard = lock();
    let wmi = Wmi::open().map_err(|_| "WMI control failed".to_string())?;
    let pkg = wmi
        .package_read()
        .map_err(|_| "读取 EC 风扇曲线失败".to_string())?;
    if pkg.len() < 40 {
        return Err("EC 风扇曲线数据无效".to_string());
    }
    let defaults = parse_fan_table(&pkg).ok_or_else(|| "EC 风扇曲线数据无效".to_string())?;
    let mut cpu_curve = defaults.cpu;
    cpu_curve.points[1] = cpu.points[1];
    cpu_curve.points[2] = cpu.points[2];
    let mut gpu_curve = defaults.gpu;
    gpu_curve.points[1] = gpu.points[1];
    gpu_curve.points[2] = gpu.points[2];
    validate_fan_curve(&cpu_curve)?;
    validate_fan_curve(&gpu_curve)?;

    let mut buf = vec![0u8; 255];
    let raw_cpu = [
        pkg[16],
        pkg[17],
        cpu_curve.points[1].temp,
        raw_from_percent(cpu_curve.points[1].duty),
        cpu_curve.points[2].temp,
        raw_from_percent(cpu_curve.points[2].duty),
        pkg[22],
        pkg[23],
    ];
    let raw_gpu = [
        pkg[24],
        pkg[25],
        gpu_curve.points[1].temp,
        raw_from_percent(gpu_curve.points[1].duty),
        gpu_curve.points[2].temp,
        raw_from_percent(gpu_curve.points[2].duty),
        pkg[30],
        pkg[31],
    ];
    let raw_fan3 = [
        pkg[32], pkg[33], pkg[34], pkg[35], pkg[36], pkg[37], pkg[38], pkg[39],
    ];
    write_fan_package(&mut buf, 0, &raw_cpu);
    write_fan_package(&mut buf, 1, &raw_gpu);
    write_fan_package(&mut buf, 2, &raw_fan3);
    wmi.package_write(&buf)
        .map_err(|_| "写入 EC 风扇曲线失败".to_string())?;
    wmi.system_control(1, 6)
        .map_err(|_| "切换自定义风扇失败".to_string())?;

    *SAVED_CURVE.lock().unwrap_or_else(PoisonError::into_inner) = Some((cpu_curve, gpu_curve));
    LAST.lock().unwrap_or_else(PoisonError::into_inner).fan_mode = Some(EcFanMode::Custom);
    for (fan_key, curve) in [
        (format!("{EC_KEY}\\Fan1"), cpu_curve),
        (format!("{EC_KEY}\\Fan2"), gpu_curve),
    ] {
        reg_set_dword(&fan_key, "T2", curve.points[1].temp as u32);
        reg_set_dword(&fan_key, "D2", curve.points[1].duty as u32);
        reg_set_dword(&fan_key, "T3", curve.points[2].temp as u32);
        reg_set_dword(&fan_key, "D3", curve.points[2].duty as u32);
    }
    persist_state();
    Ok(())
}

const KB_RAW_LEVELS: [u32; 5] = [0, 47, 95, 143, 191];

pub fn set_kb_state(
    level: u8,
    mode: u8,
    left: [u8; 3],
    mid: [u8; 3],
    right: [u8; 3],
) -> Result<(), String> {
    let level = level.min(4);
    let mode = if mode <= 8 { mode } else { 1 };
    let _guard = lock();
    let wmi = Wmi::open().map_err(|_| "WMI control failed".to_string())?;
    let fail = || "键盘背光控制失败".to_string();
    let send_color = |sub: u32, rgb: [u8; 3]| -> Result<(), ()> {
        let r = rgb[0] as u32;
        let g = rgb[1] as u32;
        let b = rgb[2] as u32;
        let scaled_b = ((b as f64) * 200.0 / 255.0).round() as u32;
        let data = ((sub & 0xFF) << 24) | (scaled_b << 16) | (r << 8) | g;
        wmi.invoke("SetKBLED", Some(data), "Data1").map(|_| ())
    };

    wmi.invoke(
        "SetKBLED",
        Some(0xF400_0000 | KB_RAW_LEVELS[level as usize]),
        "Data1",
    )
    .map_err(|_| fail())?;
    std::thread::sleep(Duration::from_millis(200));
    match mode {
        0 => {
            wmi.invoke("SetKBLED", Some(0x7000_0000), "Data1")
                .map_err(|_| fail())?;
        }
        2 => {
            send_color(0xF0, left).map_err(|_| fail())?;
            send_color(0xF1, mid).map_err(|_| fail())?;
            send_color(0xF2, right).map_err(|_| fail())?;
            wmi.invoke("SetKBLED", Some(0x1002_A000), "Data1")
                .map_err(|_| fail())?;
        }
        3 => {
            wmi.invoke("SetKBLED", Some(0x3301_0000), "Data1")
                .map_err(|_| fail())?;
        }
        4 => {
            wmi.invoke("SetKBLED", Some(0xB000_0000), "Data1")
                .map_err(|_| fail())?;
        }
        5 => {
            wmi.invoke("SetKBLED", Some(0x8000_0000), "Data1")
                .map_err(|_| fail())?;
        }
        6 => {
            wmi.invoke("SetKBLED", Some(0x9000_0000), "Data1")
                .map_err(|_| fail())?;
        }
        7 => {
            wmi.invoke("SetKBLED", Some(0xA000_0000), "Data1")
                .map_err(|_| fail())?;
        }
        _ => {
            send_color(0xF0, left).map_err(|_| fail())?;
            send_color(0xF1, mid).map_err(|_| fail())?;
            send_color(0xF2, right).map_err(|_| fail())?;
            wmi.invoke("SetKBLED", Some(0), "Data1")
                .map_err(|_| fail())?;
        }
    }
    let enable = if level == 0 { 7u32 } else { 0x0007_F001u32 };
    wmi.invoke("SetKBLED", Some(0xE000_0000 | enable), "Data1")
        .map_err(|_| fail())?;
    write_kb_registry(level, mode, left, mid, right);
    Ok(())
}

pub fn kb_sleep_secs() -> u32 {
    *KB_SLEEP_SECS.lock().unwrap_or_else(PoisonError::into_inner)
}

pub fn set_kb_sleep(secs: u32) -> Result<(), String> {
    if secs > 86_400 {
        return Err("休眠时间超出范围".to_string());
    }
    let _guard = lock();
    let wmi = Wmi::open().map_err(|_| "WMI control failed".to_string())?;
    let data = if secs == 0 {
        0
    } else {
        ((secs & 0xFFFF) << 8) | 0xFF
    };
    wmi.system_control(24, data)
        .map_err(|_| "设置键盘休眠时间失败".to_string())?;
    *KB_SLEEP_SECS.lock().unwrap_or_else(PoisonError::into_inner) = secs;
    persist_state();
    Ok(())
}

pub fn set_brightness(percent: u8) -> Result<(), String> {
    let _guard = lock();
    let wmi = Wmi::open().map_err(|_| "WMI control failed".to_string())?;
    wmi.set_monitor_brightness(percent.min(100))
        .map_err(|_| "设置屏幕亮度失败".to_string())
}

pub fn set_touchpad(on: bool) -> Result<(), String> {
    let _guard = lock();
    let wmi = Wmi::open().map_err(|_| "WMI control failed".to_string())?;
    wmi.invoke("SetTP", Some(on as u32), "Data1")
        .map(|_| ())
        .map_err(|_| "切换触控板失败".to_string())
}

pub fn set_camera(on: bool) -> Result<(), String> {
    let _guard = lock();
    let wmi = Wmi::open().map_err(|_| "WMI control failed".to_string())?;
    wmi.invoke("SetCamera", Some(on as u32), "Data1")
        .map(|_| ())
        .map_err(|_| "切换摄像头失败".to_string())
}

pub fn set_left_win(disabled: bool) -> Result<(), String> {
    let _guard = lock();
    let wmi = Wmi::open().map_err(|_| "WMI control failed".to_string())?;
    wmi.system_control(5, disabled as u32)
        .map_err(|_| "设置左 Win 键失败".to_string())?;
    reg_set_dword(
        "Software\\ControlCenter2.0",
        "LeftWinKey",
        disabled as u32,
    );
    Ok(())
}

pub fn set_lcd_off() -> Result<(), String> {
    let _guard = lock();
    let wmi = Wmi::open().map_err(|_| "WMI control failed".to_string())?;
    wmi.invoke("SetBacklightOff", Some(0), "Data1")
        .map(|_| ())
        .map_err(|_| "关闭屏幕失败".to_string())
}
