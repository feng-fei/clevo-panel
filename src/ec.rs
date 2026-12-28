//! Clevo Embedded Controller access for the privileged service.
//!
//! EC RAM reads use PawnIO's signed LpcACPIEC module (ports 0x62/0x66).
//! High-level EC controls use the firmware ACPI-WMI CLEVO_GET class, the same
//! path the original HotkeyService uses. Only fixed, validated requests are
//! exposed: no arbitrary EC address or module can be selected over IPC.

use crate::types::{EcFanMode, EcPowerMode, EcSnapshot};
use std::sync::{Mutex, PoisonError};
use std::time::{Duration, Instant};
use windows::core::{w, BSTR, PCWSTR};
use windows::Win32::Foundation::{
    CloseHandle, GENERIC_READ, GENERIC_WRITE, HANDLE,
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
use windows::Win32::System::Threading::{CreateMutexW, ReleaseMutex, WaitForSingleObject};
use windows::Win32::System::Variant::VARIANT;
use windows::Win32::System::Wmi::{
    IWbemClassObject, IWbemLocator, IWbemServices, WbemLocator, WBEM_GENERIC_FLAG_TYPE,
};

const LOAD: u32 = (41394 << 16) | (0x821 << 2);
const EXECUTE: u32 = (41394 << 16) | (0x841 << 2);
const MODULE: &[u8] = include_bytes!("../modules/LpcACPIEC.bin");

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
        if unsafe { WaitForSingleObject(mutex, 2000) }.0 != 0 {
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
        for _ in 0..8 {
            let (a, b, c) = (
                self.read_once(addr),
                self.read_once(addr),
                self.read_once(addr),
            );
            if let (Ok(a), Ok(b)) = (a, b) {
                if a == b {
                    return Ok(a);
                }
                if let Ok(c) = c {
                    if b == c {
                        return Ok(b);
                    }
                    if a == c {
                        return Ok(a);
                    }
                }
            }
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
        fan_mode: None,
        fan_offset_percent: None,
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
    if snapshot.available {
        if let Ok(wmi) = Wmi::open() {
            if let Ok(Some(level)) = wmi.invoke("GetWhiteLedKB", None, "Data") {
                snapshot.kb_brightness = Some(level);
            }
        }
        let last = last_applied();
        snapshot.power_mode = last.power_mode;
        snapshot.fan_mode = last.fan_mode;
        snapshot.fan_offset_percent = last.fan_offset_percent;
    }
    snapshot
}

pub fn set_power_mode(mode: EcPowerMode) -> Result<(), String> {
    let _guard = lock();
    let wmi = Wmi::open().map_err(|_| "WMI control failed".to_string())?;
    wmi.system_control(25, mode.code() as u32)
        .map_err(|_| "WMI control failed".to_string())?;
    LAST.lock().unwrap_or_else(PoisonError::into_inner).power_mode = Some(mode);
    Ok(())
}

pub fn set_fan_mode(mode: EcFanMode) -> Result<(), String> {
    let _guard = lock();
    let wmi = Wmi::open().map_err(|_| "WMI control failed".to_string())?;
    wmi.system_control(1, mode.code() as u32)
        .map_err(|_| "WMI control failed".to_string())?;
    LAST.lock().unwrap_or_else(PoisonError::into_inner).fan_mode = Some(mode);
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
    Ok(())
}

pub fn set_kb_brightness(level: u8) -> Result<(), String> {
    let _guard = lock();
    let wmi = Wmi::open().map_err(|_| "WMI control failed".to_string())?;
    wmi.invoke("SetWhiteLedKB", Some(level as u32), "Data1")
        .map_err(|_| "WMI control failed".to_string())
        .map(|_| ())
}
