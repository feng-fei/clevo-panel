//! Clevo Embedded Controller access for the privileged service.
//!
//! EC RAM reads use PawnIO's signed LpcACPIEC module (ports 0x62/0x66).
//! High-level EC controls use the firmware ACPI-WMI CLEVO_GET class, the same
//! path the original HotkeyService uses. Only fixed, validated requests are
//! exposed: no arbitrary EC address or module can be selected over IPC.

use crate::types::{EcFanMode, EcPowerMode, EcSnapshot};
use windows::Win32::System::Power::{GetSystemPowerStatus, SYSTEM_POWER_STATUS};
use std::ffi::c_void;
use std::sync::{Mutex, OnceLock, PoisonError};
use std::time::{Duration, Instant};
use windows::core::{w, BSTR, PCWSTR};
use windows::Win32::Foundation::{
    CloseHandle, GENERIC_READ, GENERIC_WRITE, HANDLE, HMODULE,
};
use windows::Win32::Storage::FileSystem::{
    CreateFileW, FILE_ATTRIBUTE_NORMAL, FILE_SHARE_DELETE, FILE_SHARE_READ, FILE_SHARE_WRITE,
    OPEN_EXISTING,
};
use windows::Win32::System::Com::{
    CoCreateInstance, CoInitializeEx, CoInitializeSecurity, CoSetProxyBlanket,
    CLSCTX_INPROC_SERVER, COINIT_MULTITHREADED, EOAC_NONE, RPC_C_AUTHN_LEVEL_CALL,
    RPC_C_AUTHN_LEVEL_DEFAULT, RPC_C_IMP_LEVEL_IMPERSONATE,
};
use windows::Win32::System::IO::DeviceIoControl;
use windows::Win32::System::LibraryLoader::{GetProcAddress, LoadLibraryW};
use windows::Win32::System::Performance::{
    PdhAddEnglishCounterW, PdhCloseQuery, PdhCollectQueryData, PdhGetFormattedCounterValue,
    PdhOpenQueryW, PDH_FMT_COUNTERVALUE, PDH_FMT_DOUBLE, PDH_HCOUNTER, PDH_HQUERY,
};
use windows::Win32::System::Threading::{CreateMutexW, ReleaseMutex, WaitForSingleObject};
use windows::Win32::System::Variant::VARIANT;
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

fn last_applied() -> LastApplied {
    *LAST.lock().unwrap_or_else(PoisonError::into_inner)
}

fn state_file() -> Option<std::path::PathBuf> {
    std::env::var_os("LOCALAPPDATA")
        .map(|p| std::path::PathBuf::from(p).join("ClevoPanel").join("state.txt"))
}

fn persist_last() {
    let Some(path) = state_file() else { return };
    let last = last_applied();
    if let Some(parent) = path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    let power = last.power_mode.map(|m| m.code()).unwrap_or(255);
    let fan = last.fan_mode.map(|m| m.code()).unwrap_or(255);
    let offset = last.fan_offset_percent.unwrap_or(255);
    let text = format!("power={power}\nfan={fan}\noffset={offset}\n");
    let _ = std::fs::write(path, text);
}

pub fn restore_last() {
    let Some(path) = state_file() else { return };
    let Ok(text) = std::fs::read_to_string(path) else { return };
    let mut last = LastApplied::default();
    for line in text.lines() {
        let Some((k, v)) = line.split_once('=') else { continue };
        let Ok(n) = v.trim().parse::<u8>() else { continue };
        match k.trim() {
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
                    3 | 5 => Some(EcFanMode::MaxQ),
                    _ => None,
                };
            }
            "offset" if n <= 100 => last.fan_offset_percent = Some(n),
            _ => {}
        }
    }
    *LAST.lock().unwrap_or_else(PoisonError::into_inner) = last;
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

    fn read_ascii(&self, start: u8, len: u8) -> Option<String> {
        for _ in 0..4 {
            let mut out = String::new();
            let mut ok = true;
            for addr in start..start.saturating_add(len) {
                match self.read_byte(addr) {
                    Ok(0) => break,
                    Ok(b) if (0x20..=0x7E).contains(&b) => out.push(b as char),
                    _ => {
                        ok = false;
                        break;
                    }
                }
            }
            if ok {
                let trimmed = out.trim().to_string();
                if !trimmed.is_empty() {
                    return Some(trimmed);
                }
            }
        }
        None
    }
}

struct Wmi {
    services: IWbemServices,
    class: IWbemClassObject,
}

impl Wmi {
    fn open() -> Result<Self, ()> {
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
                    &BSTR::from("ROOT\\WMI"),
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
            let mut class: Option<IWbemClassObject> = None;
            services
                .GetObject(
                    &BSTR::from("CLEVO_GET"),
                    WBEM_GENERIC_FLAG_TYPE(0),
                    None,
                    Some(&mut class),
                    None,
                )
                .map_err(|_| ())?;
            let class = class.ok_or(())?;
            Ok(Self { services, class })
        }
    }

    fn invoke(&self, method: &str, data: Option<u32>, out_prop: &str) -> Result<Option<u32>, ()> {
        unsafe {
            let name = BSTR::from(method);
            let mut in_sig: Option<IWbemClassObject> = None;
            let mut out_sig: Option<IWbemClassObject> = None;
            self.class
                .GetMethod(&name, 0, &mut in_sig, &mut out_sig)
                .map_err(|_| ())?;
            let in_params = match in_sig {
                Some(sig) => {
                    let params = sig.SpawnInstance(0).map_err(|_| ())?;
                    if let Some(value) = data {
                        params
                            .Put(&BSTR::from("Data"), 0, &VARIANT::from(value as i32), 0)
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
            Ok(i32::try_from(&value)
                .map(|v| v as u32)
                .ok()
                .or_else(|| u32::try_from(&value).ok())
                .or_else(|| i16::try_from(&value).map(|v| v as u32).ok())
                .or_else(|| u16::try_from(&value).map(|v| v as u32).ok())
                .or_else(|| i64::try_from(&value).map(|v| v as u32).ok())
                .or_else(|| u64::try_from(&value).map(|v| v as u32).ok()))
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
        0x02 | 0x05 => Some(EcFanMode::MaxQ),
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
        (temp, freq, mem_freq, power, util, None)
    }
}

fn read_ec_snapshot(ec: &Ec) -> Result<EcSnapshot, ()> {
    let cpu_temp = ec.read_byte(0x07).ok();
    let secondary_temp = ec.read_byte(0xFC).ok();
    let cpu_duty_raw = ec.read_byte(0xCE).ok();
    let gpu_duty_raw = ec.read_byte(0xCF).ok();
    let cpu_tach = match (ec.read_byte(0xD0), ec.read_byte(0xD1)) {
        (Ok(hi), Ok(lo)) => Some(u16::from_be_bytes([hi, lo])),
        _ => None,
    };
    let gpu_tach = match (ec.read_byte(0xD2), ec.read_byte(0xD3)) {
        (Ok(hi), Ok(lo)) => Some(u16::from_be_bytes([hi, lo])),
        _ => None,
    };
    let fan_mode_byte = ec.read_byte(0xE0).ok();
    let battery_percent = ec
        .read_byte(0x38)
        .ok()
        .filter(|&p| p <= 100);
    let battery_voltage_mv = match (ec.read_byte(0x32), ec.read_byte(0x33)) {
        (Ok(lo), Ok(hi)) => {
            let mv = u16::from_le_bytes([lo, hi]);
            (5_000..=25_000).contains(&mv).then_some(mv)
        }
        _ => None,
    };
    let battery_model = ec.read_ascii(0x52, 8);
    let battery_chemistry = ec.read_ascii(0x5E, 8);
    let rpm = |raw: u16| (raw > 0).then(|| (2_156_220u32 / raw as u32).min(20_000));
    let duty = |raw: Option<u8>| raw.map(|v| ((v as u32 * 100 + 127) / 255) as u8);
    Ok(EcSnapshot {
        available: true,
        cpu_temp_c: cpu_temp,
        secondary_temp_c: secondary_temp,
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
        cpu_freq_mhz: None,
        cpu_power_w: None,
        cpu_voltage_v: None,
        gpu_temp_c: None,
        gpu_freq_mhz: None,
        gpu_mem_freq_mhz: None,
        gpu_power_w: None,
        gpu_util_pct: None,
        gpu_voltage_v: None,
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
    if snapshot.available {
        if let Ok(wmi) = Wmi::open() {
            if let Ok(Some(level)) = wmi.invoke("GetWhiteLedKB", None, "Data") {
                snapshot.kb_brightness = Some(level);
            }
        }
        let last = last_applied();
        snapshot.power_mode = last.power_mode;
        if snapshot.fan_mode.is_none() {
            snapshot.fan_mode = last.fan_mode;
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
    snapshot
}

pub fn set_power_mode(mode: EcPowerMode) -> Result<(), String> {
    let _guard = lock();
    let wmi = Wmi::open().map_err(|_| "WMI control failed".to_string())?;
    wmi.system_control(25, mode.code() as u32)
        .map_err(|_| "WMI control failed".to_string())?;
    LAST.lock().unwrap_or_else(PoisonError::into_inner).power_mode = Some(mode);
    persist_last();
    Ok(())
}

pub fn set_fan_mode(mode: EcFanMode) -> Result<(), String> {
    let _guard = lock();
    let wmi = Wmi::open().map_err(|_| "WMI control failed".to_string())?;
    wmi.system_control(1, mode.code() as u32)
        .map_err(|_| "WMI control failed".to_string())?;
    LAST.lock().unwrap_or_else(PoisonError::into_inner).fan_mode = Some(mode);
    persist_last();
    Ok(())
}

pub fn set_fan_offset(percent: u8) -> Result<(), String> {
    if percent > 100 {
        return Err("fan offset out of range".to_string());
    }
    let _guard = lock();
    let wmi = Wmi::open().map_err(|_| "WMI control failed".to_string())?;
    let raw = ((percent as f64) * 255.0 / 100.0).round() as u32;
    wmi.system_control(14, raw).map_err(|_| "WMI control failed".to_string())?;
    LAST.lock().unwrap_or_else(PoisonError::into_inner).fan_offset_percent = Some(percent);
    persist_last();
    Ok(())
}

pub fn set_kb_brightness(level: u8) -> Result<(), String> {
    let _guard = lock();
    let wmi = Wmi::open().map_err(|_| "WMI control failed".to_string())?;
    wmi.invoke("SetWhiteLedKB", Some(level as u32), "Data1")
        .map_err(|_| "WMI control failed".to_string())
        .map(|_| ())
}
