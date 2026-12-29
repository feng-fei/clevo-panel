//! Optional GPU performance tuning for this Clevo/Terrans Force T1000.
//!
//! Everything in this module goes through NVIDIA's NVML (`nvml.dll`, loaded
//! dynamically at runtime).  No NVAPI calls, no MSR writes and no EC/WMI
//! writes are performed.
//!
//! Hardware support is probed on the real machine at runtime:
//! * GPU clock lock (nvmlDeviceSetGpuLockedClocks / nvmlDeviceSetMemoryLockedClocks)
//! * GPU power limit (nvmlDeviceSetPowerManagementLimit)
//! * GPU clock offsets (nvmlDeviceGetClockOffsets / nvmlDeviceSetClockOffsets)
//!
//! Re-verified on the GTX 1070 Max-Q with 90 W vBIOS 86.04.80.00.7f and
//! driver 582.78: clock locking and runtime power-limit changes are still
//! rejected with NVML_ERROR_NOT_SUPPORTED (the 90 W limit is fixed by vBIOS),
//! while the P0 clock-offset interface works and is exposed through the extra
//! public `*_gpu_clock_offsets` helpers.  All capability tests are reversible
//! no-ops (write + restore); unsupported operations return a clear Chinese
//! error instead of faking it.

use std::ffi::{c_char, c_void};
use std::sync::{Mutex, OnceLock};

use windows::Win32::Foundation::HMODULE;
use windows::Win32::System::LibraryLoader::{GetProcAddress, LoadLibraryW};

// --- NVML constants (nvml.h) ------------------------------------------------

const NVML_SUCCESS: i32 = 0;
const NVML_ERROR_UNINITIALIZED: i32 = 1;
const NVML_ERROR_INVALID_ARGUMENT: i32 = 2;
const NVML_ERROR_NOT_SUPPORTED: i32 = 3;
const NVML_ERROR_NO_PERMISSION: i32 = 4;
const NVML_ERROR_NOT_FOUND: i32 = 5;
const NVML_ERROR_DRIVER_NOT_LOADED: i32 = 8;
const NVML_ERROR_ARGUMENT_VERSION_MISMATCH: i32 = 25;

const NVML_CLOCK_GRAPHICS: i32 = 0;
const NVML_CLOCK_MEM: i32 = 2;
const NVML_PSTATE_0: i32 = 0;

// --- Public types / required API -------------------------------------------

#[derive(Debug, Clone, Default, PartialEq)]
pub struct OverclockInfo {
    pub gpu_available: bool,
    pub gpu_name: Option<String>,
    pub gpu_driver: Option<String>,
    pub gpu_vbios: Option<String>,
    pub gpu_locked_core_mhz: Option<u32>,
    pub gpu_locked_mem_mhz: Option<u32>,
    pub gpu_default_core_mhz: Option<u32>,
    pub gpu_max_core_mhz: Option<u32>,
    pub gpu_power_limit_w: Option<u32>,
    pub gpu_default_power_limit_w: Option<u32>,
    pub gpu_min_power_limit_w: Option<u32>,
    pub gpu_max_power_limit_w: Option<u32>,
    pub gpu_lock_supported: bool,
    pub gpu_power_limit_supported: bool,
    pub cpu_oc_supported: bool,
    pub notes: Vec<String>,
}

/// NVML `nvmlClockOffset_v1_t`: version 1, structure size 24 bytes.
/// Verified against nvml.h layout:
/// version (u32), type (i32), pstate (i32), clockOffsetMHz (i32),
/// minClockOffsetMHz (i32), maxClockOffsetMHz (i32).
#[repr(C)]
#[derive(Debug, Clone, Copy)]
struct NvmlClockOffset {
    version: u32,
    clock_type: i32,
    pstate: i32,
    clock_offset_mhz: i32,
    min_clock_offset_mhz: i32,
    max_clock_offset_mhz: i32,
}

// NVML_STRUCT_VERSION(ClockOffset, 1) = sizeof(struct) | (1 << 24)
const CLOCK_OFFSET_V1: u32 = (1 << 24) | (std::mem::size_of::<NvmlClockOffset>() as u32);
const _: () = assert!(std::mem::size_of::<NvmlClockOffset>() == 24);

// --- Dynamic NVML bindings --------------------------------------------------

type FnInit = unsafe extern "system" fn() -> i32;
type FnGetCount = unsafe extern "system" fn(*mut u32) -> i32;
type FnGetHandle = unsafe extern "system" fn(u32, *mut *mut c_void) -> i32;
type FnGetName = unsafe extern "system" fn(*mut c_void, *mut c_char, u32) -> i32;
type FnGetDriver = unsafe extern "system" fn(*mut c_char, u32) -> i32;
type FnGetVbios = unsafe extern "system" fn(*mut c_void, *mut c_char, u32) -> i32;
type FnGetClock = unsafe extern "system" fn(*mut c_void, i32, *mut u32) -> i32;
type FnGetPower = unsafe extern "system" fn(*mut c_void, *mut u32) -> i32;
type FnGetConstraints = unsafe extern "system" fn(*mut c_void, *mut u32, *mut u32) -> i32;
type FnLockClocks = unsafe extern "system" fn(*mut c_void, u32, u32) -> i32;
type FnResetClocks = unsafe extern "system" fn(*mut c_void) -> i32;
type FnSetPower = unsafe extern "system" fn(*mut c_void, u32) -> i32;
type FnGetClockOffset = unsafe extern "system" fn(*mut c_void, *mut NvmlClockOffset) -> i32;
type FnSetClockOffset = unsafe extern "system" fn(*mut c_void, *mut NvmlClockOffset) -> i32;

struct NvmlApi {
    get_count: FnGetCount,
    get_handle: FnGetHandle,
    get_name: FnGetName,
    get_driver: FnGetDriver,
    get_vbios: Option<FnGetVbios>,
    get_max_clock_info: FnGetClock,
    get_default_apps_clock: Option<FnGetClock>,
    get_power_limit: Option<FnGetPower>,
    get_enforced_power_limit: Option<FnGetPower>,
    get_power_default_limit: Option<FnGetPower>,
    get_power_constraints: Option<FnGetConstraints>,
    set_power_limit: Option<FnSetPower>,
    set_gpu_locked_clocks: Option<FnLockClocks>,
    reset_gpu_locked_clocks: Option<FnResetClocks>,
    set_mem_locked_clocks: Option<FnLockClocks>,
    reset_mem_locked_clocks: Option<FnResetClocks>,
    get_clock_offsets: Option<FnGetClockOffset>,
    set_clock_offsets: Option<FnSetClockOffset>,
}

unsafe fn nvml_symbol<T: Copy>(library: HMODULE, name: windows::core::PCSTR) -> Option<T> {
    let symbol = GetProcAddress(library, name)?;
    Some(std::mem::transmute_copy(&symbol))
}

fn nvml_api() -> Option<&'static NvmlApi> {
    static API: OnceLock<Option<NvmlApi>> = OnceLock::new();
    API.get_or_init(|| unsafe {
        let library = LoadLibraryW(windows::core::w!("nvml.dll")).ok()?;
        let init: FnInit = nvml_symbol(library, windows::core::s!("nvmlInit_v2"))?;
        if init() != NVML_SUCCESS {
            return None;
        }
        Some(NvmlApi {
            get_count: nvml_symbol(library, windows::core::s!("nvmlDeviceGetCount_v2"))?,
            get_handle: nvml_symbol(library, windows::core::s!("nvmlDeviceGetHandleByIndex_v2"))?,
            get_name: nvml_symbol(library, windows::core::s!("nvmlDeviceGetName"))?,
            get_driver: nvml_symbol(library, windows::core::s!("nvmlSystemGetDriverVersion"))?,
            get_vbios: nvml_symbol(library, windows::core::s!("nvmlDeviceGetVbiosVersion")),
            get_max_clock_info: nvml_symbol(library, windows::core::s!("nvmlDeviceGetMaxClockInfo"))?,
            get_default_apps_clock: nvml_symbol(
                library,
                windows::core::s!("nvmlDeviceGetDefaultApplicationsClock"),
            ),
            get_power_limit: nvml_symbol(
                library,
                windows::core::s!("nvmlDeviceGetPowerManagementLimit"),
            ),
            get_enforced_power_limit: nvml_symbol(
                library,
                windows::core::s!("nvmlDeviceGetEnforcedPowerLimit"),
            ),
            get_power_default_limit: nvml_symbol(
                library,
                windows::core::s!("nvmlDeviceGetPowerManagementDefaultLimit"),
            ),
            get_power_constraints: nvml_symbol(
                library,
                windows::core::s!("nvmlDeviceGetPowerManagementLimitConstraints"),
            ),
            set_power_limit: nvml_symbol(
                library,
                windows::core::s!("nvmlDeviceSetPowerManagementLimit"),
            ),
            set_gpu_locked_clocks: nvml_symbol(
                library,
                windows::core::s!("nvmlDeviceSetGpuLockedClocks"),
            ),
            reset_gpu_locked_clocks: nvml_symbol(
                library,
                windows::core::s!("nvmlDeviceResetGpuLockedClocks"),
            ),
            set_mem_locked_clocks: nvml_symbol(
                library,
                windows::core::s!("nvmlDeviceSetMemoryLockedClocks"),
            ),
            reset_mem_locked_clocks: nvml_symbol(
                library,
                windows::core::s!("nvmlDeviceResetMemoryLockedClocks"),
            ),
            get_clock_offsets: nvml_symbol(
                library,
                windows::core::s!("nvmlDeviceGetClockOffsets"),
            ),
            set_clock_offsets: nvml_symbol(
                library,
                windows::core::s!("nvmlDeviceSetClockOffsets"),
            ),
        })
    })
    .as_ref()
}

fn device_handle(api: &NvmlApi) -> Option<*mut c_void> {
    unsafe {
        let mut count: u32 = 0;
        if (api.get_count)(&mut count) != NVML_SUCCESS || count == 0 {
            return None;
        }
        let mut device: *mut c_void = std::ptr::null_mut();
        if (api.get_handle)(0, &mut device) != NVML_SUCCESS || device.is_null() {
            return None;
        }
        Some(device)
    }
}

fn require_device() -> Result<(&'static NvmlApi, *mut c_void), String> {
    let api = nvml_api()
        .ok_or_else(|| "未找到或无法初始化 NVML（nvml.dll），GPU 调节不可用".to_string())?;
    let device = device_handle(api).ok_or_else(|| "未检测到可用的 NVIDIA GPU".to_string())?;
    Ok((api, device))
}

// --- Small helpers ----------------------------------------------------------

fn c_string(buf: &[u8]) -> Option<String> {
    let len = buf.iter().position(|&b| b == 0).unwrap_or(buf.len());
    if len == 0 {
        return None;
    }
    let text = String::from_utf8_lossy(&buf[..len]).trim().to_string();
    if text.is_empty() {
        None
    } else {
        Some(text)
    }
}

fn rc_text(rc: i32) -> &'static str {
    match rc {
        NVML_ERROR_UNINITIALIZED => "NVML 尚未初始化",
        NVML_ERROR_INVALID_ARGUMENT => "参数无效或超出支持范围",
        NVML_ERROR_NOT_SUPPORTED => "此 GPU/驱动不支持该操作",
        NVML_ERROR_NO_PERMISSION => "权限不足，需以管理员身份运行",
        NVML_ERROR_NOT_FOUND => "未找到对应设备或对象",
        NVML_ERROR_DRIVER_NOT_LOADED => "NVIDIA 驱动未加载",
        NVML_ERROR_ARGUMENT_VERSION_MISMATCH => "NVML 参数版本不匹配",
        _ => "NVML 调用失败",
    }
}

fn nvml_error(action: &str, rc: i32) -> String {
    format!("{}失败：{}（错误码 {}）", action, rc_text(rc), rc)
}

fn mw_to_w(mw: u32) -> u32 {
    ((mw as u64 + 500) / 1000) as u32
}

fn mw_min_to_w(mw: u32) -> u32 {
    mw / 1000 + u32::from(mw % 1000 != 0)
}

fn mw_max_to_w(mw: u32) -> u32 {
    mw / 1000
}

fn w_to_mw(watts: u32) -> Option<u32> {
    watts.checked_mul(1000)
}

// Last clock lock applied through this process (NVML has no portable getter).
static APPLIED_LOCK: Mutex<Option<(u32, u32)>> = Mutex::new(None);

fn applied_lock() -> Option<(u32, u32)> {
    match APPLIED_LOCK.lock() {
        Ok(guard) => *guard,
        Err(poisoned) => *poisoned.into_inner(),
    }
}

fn set_applied_lock(value: Option<(u32, u32)>) {
    match APPLIED_LOCK.lock() {
        Ok(mut guard) => *guard = value,
        Err(poisoned) => {
            let mut guard = poisoned.into_inner();
            *guard = value;
        }
    }
}

// --- NVML read helpers ------------------------------------------------------

fn read_max_clock(api: &NvmlApi, device: *mut c_void, clock_type: i32) -> Option<u32> {
    unsafe {
        let mut mhz: u32 = 0;
        if (api.get_max_clock_info)(device, clock_type, &mut mhz) == NVML_SUCCESS && mhz > 0 {
            Some(mhz)
        } else {
            None
        }
    }
}

fn read_default_apps_clock(api: &NvmlApi, device: *mut c_void, clock_type: i32) -> Option<u32> {
    unsafe {
        let get = api.get_default_apps_clock?;
        let mut mhz: u32 = 0;
        if get(device, clock_type, &mut mhz) == NVML_SUCCESS && mhz > 0 {
            Some(mhz)
        } else {
            None
        }
    }
}

/// Returns `(core_lo, core_hi, mem_lo, mem_hi)` in MHz.
///
/// `*_lo` is the default applications clock when NVML reports it, otherwise
/// the stock max clock (so a clock lock can never be set below stock boost
/// on drivers that do not expose the default-applications clock).
/// `mem_hi` is the NVML max memory clock (NVML rejects locks above it).
fn clock_ranges(api: &NvmlApi, device: *mut c_void) -> Option<(u32, u32, u32, u32)> {
    let max_core = read_max_clock(api, device, NVML_CLOCK_GRAPHICS)?;
    let default_core =
        read_default_apps_clock(api, device, NVML_CLOCK_GRAPHICS).unwrap_or(max_core);
    let core_lo = default_core.min(max_core);

    let max_mem = read_max_clock(api, device, NVML_CLOCK_MEM)?;
    let default_mem = read_default_apps_clock(api, device, NVML_CLOCK_MEM).unwrap_or(max_mem);
    let mem_lo = default_mem.min(max_mem);
    let mem_hi = max_mem.max(mem_lo);
    Some((core_lo, max_core, mem_lo, mem_hi))
}

fn read_power_mw(api: &NvmlApi, device: *mut c_void) -> Option<u32> {
    unsafe {
        if let Some(get) = api.get_power_limit {
            let mut mw: u32 = 0;
            if get(device, &mut mw) == NVML_SUCCESS && mw > 0 {
                return Some(mw);
            }
        }
        if let Some(get) = api.get_enforced_power_limit {
            let mut mw: u32 = 0;
            if get(device, &mut mw) == NVML_SUCCESS && mw > 0 {
                return Some(mw);
            }
        }
        None
    }
}

/// Returns `(min_mw, default_mw, max_mw)`.
fn power_limits_mw(api: &NvmlApi, device: *mut c_void) -> Option<(u32, u32, u32)> {
    unsafe {
        let get_constraints = api.get_power_constraints?;
        let mut min_mw: u32 = 0;
        let mut max_mw: u32 = 0;
        if get_constraints(device, &mut min_mw, &mut max_mw) != NVML_SUCCESS
            || max_mw == 0
            || min_mw > max_mw
        {
            return None;
        }
        let mut default_mw: u32 = 0;
        if let Some(get_default) = api.get_power_default_limit {
            let _ = get_default(device, &mut default_mw);
        }
        let default_mw = if default_mw == 0 {
            min_mw
        } else {
            default_mw.clamp(min_mw, max_mw)
        };
        Some((min_mw, default_mw, max_mw))
    }
}

// --- Clock offsets (nvmlClockOffset_v1_t) -----------------------------------

fn get_clock_offset(
    api: &NvmlApi,
    device: *mut c_void,
    clock_type: i32,
) -> Result<NvmlClockOffset, i32> {
    unsafe {
        let get = api.get_clock_offsets.ok_or(NVML_ERROR_NOT_SUPPORTED)?;
        let mut info = NvmlClockOffset {
            version: CLOCK_OFFSET_V1,
            clock_type,
            pstate: NVML_PSTATE_0,
            clock_offset_mhz: 0,
            min_clock_offset_mhz: 0,
            max_clock_offset_mhz: 0,
        };
        let rc = get(device, &mut info);
        if rc != NVML_SUCCESS {
            return Err(rc);
        }
        if info.min_clock_offset_mhz > info.max_clock_offset_mhz {
            return Err(NVML_ERROR_INVALID_ARGUMENT);
        }
        Ok(info)
    }
}

fn set_clock_offset(
    api: &NvmlApi,
    device: *mut c_void,
    clock_type: i32,
    offset_mhz: i32,
) -> Result<(), i32> {
    unsafe {
        let set = api.set_clock_offsets.ok_or(NVML_ERROR_NOT_SUPPORTED)?;
        let mut info = NvmlClockOffset {
            version: CLOCK_OFFSET_V1,
            clock_type,
            pstate: NVML_PSTATE_0,
            clock_offset_mhz: offset_mhz,
            min_clock_offset_mhz: 0,
            max_clock_offset_mhz: 0,
        };
        let rc = set(device, &mut info);
        if rc == NVML_SUCCESS {
            Ok(())
        } else {
            Err(rc)
        }
    }
}

fn offsets_probe(
    api: &NvmlApi,
    device: *mut c_void,
) -> Option<(NvmlClockOffset, NvmlClockOffset)> {
    let core = get_clock_offset(api, device, NVML_CLOCK_GRAPHICS).ok()?;
    let mem = get_clock_offset(api, device, NVML_CLOCK_MEM).ok()?;
    Some((core, mem))
}

// --- Capability probes (cached; reversible no-op writes) --------------------

/// Tests whether NVML locked clocks work by locking to the stock test values
/// and immediately resetting.  Cached for the lifetime of the process so a
/// supported GPU is not repeatedly touched by `refresh()`.
fn lock_probe_rc(
    api: &NvmlApi,
    device: *mut c_void,
    core_test_mhz: u32,
    mem_test_mhz: u32,
) -> i32 {
    static RESULT: OnceLock<i32> = OnceLock::new();
    *RESULT.get_or_init(|| unsafe {
        let (
            Some(set_core),
            Some(reset_core),
            Some(set_mem),
            Some(reset_mem),
        ) = (
            api.set_gpu_locked_clocks,
            api.reset_gpu_locked_clocks,
            api.set_mem_locked_clocks,
            api.reset_mem_locked_clocks,
        )
        else {
            return NVML_ERROR_NOT_SUPPORTED;
        };
        if core_test_mhz == 0 || mem_test_mhz == 0 {
            return NVML_ERROR_INVALID_ARGUMENT;
        }
        let rc = set_core(device, core_test_mhz, core_test_mhz);
        if rc != NVML_SUCCESS {
            return rc;
        }
        let mem_rc = set_mem(device, mem_test_mhz, mem_test_mhz);
        if mem_rc == NVML_SUCCESS {
            let _ = reset_mem(device);
        }
        let _ = reset_core(device);
        if mem_rc == NVML_SUCCESS {
            NVML_SUCCESS
        } else {
            mem_rc
        }
    })
}

/// Tests whether the power limit can be written by writing the current limit
/// back (a no-op when supported); returns NOT_SUPPORTED / NO_PERMISSION
/// otherwise.  Cached for the lifetime of the process.
fn power_probe_rc(api: &NvmlApi, device: *mut c_void, test_mw: u32) -> i32 {
    static RESULT: OnceLock<i32> = OnceLock::new();
    *RESULT.get_or_init(|| unsafe {
        let Some(set) = api.set_power_limit else {
            return NVML_ERROR_NOT_SUPPORTED;
        };
        if test_mw == 0 {
            return NVML_ERROR_INVALID_ARGUMENT;
        }
        set(device, test_mw)
    })
}

// --- Public API -------------------------------------------------------------

/// Probes GPU/CPU tuning capabilities.  Read-only apart from two reversible
/// capability tests (lock clocks to stock max + reset, power limit write of
/// the current value), both executed once per process and cached.
pub fn probe() -> OverclockInfo {
    let mut info = OverclockInfo {
        cpu_oc_supported: false,
        ..OverclockInfo::default()
    };

    info.notes.push(
        "CPU 超频：i7-8750H 为锁倍频移动处理器，不支持倍频/BCLK 超频（未写入 MSR），CPU 超频不可用".into(),
    );
    info.notes.push(
        "NVAPI 超频：未实现（NvAPI_GPU_SetPstates20 等结构体布局未经核实，不进行未公开的写入）".into(),
    );
    info.notes
        .push("内存 XMP/超频：Clevo WMI/EC 无公开内存超频接口，不支持".into());

    let Some(api) = nvml_api() else {
        info.notes
            .push("未找到或无法初始化 NVML（nvml.dll），GPU 调节不可用".into());
        return info;
    };
    let Some(device) = device_handle(api) else {
        info.notes.push("未检测到 NVIDIA GPU，GPU 调节不可用".into());
        return info;
    };

    info.gpu_available = true;

    let mut name_buf = [0u8; 128];
    let name = unsafe {
        if (api.get_name)(
            device,
            name_buf.as_mut_ptr() as *mut c_char,
            name_buf.len() as u32,
        ) == NVML_SUCCESS
        {
            c_string(&name_buf)
        } else {
            None
        }
    };
    info.gpu_name = name;

    let mut driver_buf = [0u8; 80];
    let driver = unsafe {
        if (api.get_driver)(
            driver_buf.as_mut_ptr() as *mut c_char,
            driver_buf.len() as u32,
        ) == NVML_SUCCESS
        {
            c_string(&driver_buf)
        } else {
            None
        }
    };
    info.gpu_driver = driver;

    let mut vbios_buf = [0u8; 64];
    info.gpu_vbios = unsafe {
        if let Some(get) = api.get_vbios {
            if get(
                device,
                vbios_buf.as_mut_ptr() as *mut c_char,
                vbios_buf.len() as u32,
            ) == NVML_SUCCESS
            {
                c_string(&vbios_buf)
            } else {
                None
            }
        } else {
            None
        }
    };

    let mut header = match (&info.gpu_name, &info.gpu_driver) {
        (Some(n), Some(d)) => format!("NVML 已连接：{}（驱动 {}）", n, d),
        (Some(n), None) => format!("NVML 已连接：{}", n),
        (None, Some(d)) => format!("NVML 已连接（驱动 {}）", d),
        (None, None) => "NVML 已连接".to_string(),
    };
    if let Some(vbios) = &info.gpu_vbios {
        header.push_str(&format!("，vBIOS {}", vbios));
    }
    info.notes.push(header);

    if let Some((core, mem)) = applied_lock() {
        info.gpu_locked_core_mhz = Some(core);
        info.gpu_locked_mem_mhz = Some(mem);
    }

    // Clocks.
    let max_core = read_max_clock(api, device, NVML_CLOCK_GRAPHICS);
    let default_core = read_default_apps_clock(api, device, NVML_CLOCK_GRAPHICS);
    info.gpu_max_core_mhz = max_core;
    info.gpu_default_core_mhz = default_core.or(max_core);
    if default_core.is_none() && max_core.is_some() {
        info.notes.push(
            "NVML 未报告默认应用核心频率（Not Supported），默认核心频率按最高频率显示"
                .into(),
        );
    }

    // Power limit.
    let pl_current = read_power_mw(api, device);
    let pl_limits = power_limits_mw(api, device);
    info.gpu_power_limit_w = pl_current.map(mw_to_w);
    if let Some((min_mw, default_mw, max_mw)) = pl_limits {
        info.gpu_min_power_limit_w = Some(mw_min_to_w(min_mw));
        info.gpu_default_power_limit_w = Some(mw_to_w(default_mw));
        info.gpu_max_power_limit_w = Some(mw_to_w(max_mw));
    }

    // Clock lock capability.
    let ranges = clock_ranges(api, device);
    let lock_rc = match ranges {
        Some((core_lo, _core_hi, mem_lo, _mem_hi)) => {
            lock_probe_rc(api, device, core_lo, mem_lo)
        }
        None => NVML_ERROR_NOT_SUPPORTED,
    };
    info.gpu_lock_supported = lock_rc == NVML_SUCCESS;
    let lock_note = match lock_rc {
        NVML_SUCCESS => {
            let (core_lo, core_hi, mem_lo, mem_hi) =
                ranges.unwrap_or((0, 0, 0, 0));
            format!(
                "GPU 锁频可用（已通过写入并恢复测试）：核心 {}..={} MHz，显存 {}..={} MHz",
                core_lo, core_hi, mem_lo, mem_hi
            )
        }
        NVML_ERROR_NOT_SUPPORTED => {
            "GPU 锁频不受支持：nvmlDeviceSetGpuLockedClocks / nvidia-smi -lgc 在此移动版 GPU/驱动上返回 NOT_SUPPORTED".into()
        }
        NVML_ERROR_NO_PERMISSION => {
            "GPU 锁频需要管理员权限（当前进程未提升）".into()
        }
        other => format!("GPU 锁频不可用：{}", rc_text(other)),
    };
    info.notes.push(lock_note);

    // Power limit capability.
    let power_rc = match pl_limits {
        Some((min_mw, default_mw, max_mw)) => {
            let test_mw = pl_current.unwrap_or(default_mw).clamp(min_mw, max_mw);
            power_probe_rc(api, device, test_mw)
        }
        None => NVML_ERROR_NOT_SUPPORTED,
    };
    info.gpu_power_limit_supported = power_rc == NVML_SUCCESS;
    let power_note = match power_rc {
        NVML_SUCCESS => {
            "GPU 功耗限制可调（nvmlDeviceSetPowerManagementLimit 写入验证通过）".into()
        }
        NVML_ERROR_NOT_SUPPORTED => {
            let mut note = String::from(
                "GPU 功耗限制不可调：nvmlDeviceSetPowerManagementLimit / nvidia-smi -pl 返回 NOT_SUPPORTED",
            );
            if let (Some(cur), Some((_min, _default, max))) = (pl_current, pl_limits) {
                note.push_str(&format!(
                    "（当前强制功耗 {} W，上限 {} W）",
                    mw_to_w(cur),
                    mw_to_w(max)
                ));
            }
            note
        }
        NVML_ERROR_NO_PERMISSION => {
            "GPU 功耗限制调节需要管理员权限（当前进程未提升）".into()
        }
        other => format!("GPU 功耗限制不可用：{}", rc_text(other)),
    };
    info.notes.push(power_note);
    if let (Some(default_w), Some(max_w)) = (
        info.gpu_default_power_limit_w,
        info.gpu_max_power_limit_w,
    ) {
        info.notes.push(format!(
            "GPU 当前 vBIOS 默认/上限功耗 {} W / {} W（90 W vBIOS 下由固件固定，驱动仍拒绝运行时改功耗墙与锁频）",
            default_w, max_w
        ));
    }

    // Clock offsets (the path that actually works on this laptop GPU).
    match offsets_probe(api, device) {
        Some((core, mem)) => {
            info.notes.push(format!(
                "NVML 频率偏移接口可用（P0）：核心 {}..{:+} MHz（当前 {:+}），显存 {}..{:+} MHz（当前 {:+}）；需管理员权限，可用 apply_gpu_clock_offsets 应用",
                core.min_clock_offset_mhz,
                core.max_clock_offset_mhz,
                core.clock_offset_mhz,
                mem.min_clock_offset_mhz,
                mem.max_clock_offset_mhz,
                mem.clock_offset_mhz
            ));
            if core.clock_offset_mhz != 0 || mem.clock_offset_mhz != 0 {
                info.notes.push(format!(
                    "检测到已应用的 GPU 频率偏移：核心 {:+} MHz，显存 {:+} MHz（可用 reset_gpu_clock_offsets / reset_all 恢复）",
                    core.clock_offset_mhz, mem.clock_offset_mhz
                ));
            }
        }
        None => info
            .notes
            .push("NVML 频率偏移接口（nvmlDeviceGetClockOffsets）不可用".into()),
    }

    info
}

/// Re-probes the hardware (same as `probe()`; capability tests stay cached).
pub fn refresh() -> OverclockInfo {
    probe()
}

/// Locks the GPU core and memory clocks via NVML locked clocks.  Rejected with
/// a clear error on GPUs/drivers that do not support locked clocks (such as
/// this GTX 1070 Max-Q on driver 582.78 / 90 W vBIOS).
pub fn apply_gpu_clock_lock(core_mhz: u32, mem_mhz: u32) -> Result<(), String> {
    let (api, device) = require_device()?;
    let ranges = clock_ranges(api, device)
        .ok_or_else(|| "无法读取 GPU 锁频范围（NVML 未返回最大核心/显存频率）".to_string())?;
    let (core_lo, core_hi, mem_lo, mem_hi) = ranges;

    let lock_rc = lock_probe_rc(api, device, core_lo, mem_lo);
    if lock_rc != NVML_SUCCESS {
        return Err(format!(
            "此 GPU/驱动不支持锁定频率：{}，无法锁定核心 {} MHz / 显存 {} MHz；可改用频率偏移超频",
            nvml_error("nvmlDeviceSetGpuLockedClocks", lock_rc),
            core_mhz,
            mem_mhz
        ));
    }

    if core_mhz < core_lo || core_mhz > core_hi {
        return Err(format!(
            "核心锁频 {} MHz 超出允许范围 {}..={} MHz",
            core_mhz, core_lo, core_hi
        ));
    }
    if mem_mhz < mem_lo || mem_mhz > mem_hi {
        return Err(format!(
            "显存锁频 {} MHz 超出允许范围 {}..={} MHz",
            mem_mhz, mem_lo, mem_hi
        ));
    }

    let (Some(set_core), Some(reset_core), Some(set_mem), Some(_reset_mem)) = (
        api.set_gpu_locked_clocks,
        api.reset_gpu_locked_clocks,
        api.set_mem_locked_clocks,
        api.reset_mem_locked_clocks,
    ) else {
        return Err("当前 NVML 版本缺少锁频接口（nvmlDeviceSetGpuLockedClocks）".to_string());
    };

    unsafe {
        let rc = set_core(device, core_mhz, core_mhz);
        if rc != NVML_SUCCESS {
            return Err(nvml_error("锁定核心频率", rc));
        }
        let mem_rc = set_mem(device, mem_mhz, mem_mhz);
        if mem_rc != NVML_SUCCESS {
            let _ = reset_core(device);
            return Err(nvml_error("锁定显存频率", mem_rc));
        }
    }
    set_applied_lock(Some((core_mhz, mem_mhz)));
    Ok(())
}

/// Releases NVML locked clocks (core and memory).
pub fn reset_gpu_clock_lock() -> Result<(), String> {
    let (api, device) = require_device()?;
    let lock_rc = match clock_ranges(api, device) {
        Some((core_lo, _core_hi, mem_lo, _mem_hi)) => {
            lock_probe_rc(api, device, core_lo, mem_lo)
        }
        None => NVML_ERROR_NOT_SUPPORTED,
    };
    if lock_rc != NVML_SUCCESS {
        return Err(format!(
            "此 GPU/驱动不支持锁定频率，无需解除锁定：{}",
            nvml_error("nvmlDeviceSetGpuLockedClocks", lock_rc)
        ));
    }
    reset_lock_inner(api, device)?;
    set_applied_lock(None);
    Ok(())
}

fn reset_lock_inner(api: &NvmlApi, device: *mut c_void) -> Result<(), String> {
    let (Some(reset_core), Some(reset_mem)) = (
        api.reset_gpu_locked_clocks,
        api.reset_mem_locked_clocks,
    ) else {
        return Err("当前 NVML 版本缺少锁频复位接口".to_string());
    };
    unsafe {
        let rc = reset_core(device);
        if rc != NVML_SUCCESS {
            return Err(nvml_error("解除核心锁频", rc));
        }
        let rc = reset_mem(device);
        if rc != NVML_SUCCESS {
            return Err(nvml_error("解除显存锁频", rc));
        }
    }
    Ok(())
}

/// Sets the GPU power limit in watts via nvmlDeviceSetPowerManagementLimit.
/// Validates against the NVML min/max constraints and rejects unsupported
/// GPUs/drivers with a clear error.
pub fn set_gpu_power_limit(watts: u32) -> Result<(), String> {
    let (api, device) = require_device()?;
    let (min_mw, default_mw, max_mw) = power_limits_mw(api, device)
        .ok_or_else(|| "无法读取 GPU 功耗范围（NVML 未返回功耗上下限）".to_string())?;

    let power_rc = power_probe_rc(api, device, default_mw);
    if power_rc != NVML_SUCCESS {
        return Err(format!(
            "此 GPU/驱动不支持调节功耗限制：{}，无法设置为 {} W",
            nvml_error("nvmlDeviceSetPowerManagementLimit", power_rc),
            watts
        ));
    }

    let min_w = mw_min_to_w(min_mw);
    let max_w = mw_max_to_w(max_mw);
    if watts < min_w || watts > max_w {
        return Err(format!(
            "GPU 功耗限制 {} W 超出允许范围 {}..={} W",
            watts, min_w, max_w
        ));
    }

    let mw = w_to_mw(watts).ok_or_else(|| "GPU 功耗限制数值过大".to_string())?;
    let set = api
        .set_power_limit
        .ok_or_else(|| "当前 NVML 版本缺少功耗限制接口".to_string())?;
    unsafe {
        let rc = set(device, mw);
        if rc != NVML_SUCCESS {
            return Err(nvml_error("设置 GPU 功耗限制", rc));
        }
    }
    Ok(())
}

/// Restores the default GPU power limit reported by NVML.
pub fn reset_gpu_power_limit() -> Result<(), String> {
    let (api, device) = require_device()?;
    let (_min_mw, default_mw, _max_mw) = power_limits_mw(api, device)
        .ok_or_else(|| "无法读取 GPU 功耗范围（NVML 未返回功耗上下限）".to_string())?;

    let power_rc = power_probe_rc(api, device, default_mw);
    if power_rc != NVML_SUCCESS {
        return Err(format!(
            "此 GPU/驱动不支持调节功耗限制，无需重置：{}",
            nvml_error("nvmlDeviceSetPowerManagementLimit", power_rc)
        ));
    }
    reset_power_inner(api, device, default_mw)
}

fn reset_power_inner(
    api: &NvmlApi,
    device: *mut c_void,
    default_mw: u32,
) -> Result<(), String> {
    let set = api
        .set_power_limit
        .ok_or_else(|| "当前 NVML 版本缺少功耗限制接口".to_string())?;
    unsafe {
        let rc = set(device, default_mw);
        if rc != NVML_SUCCESS {
            return Err(nvml_error("恢复 GPU 默认功耗限制", rc));
        }
    }
    Ok(())
}

// --- Extra public API: NVML clock offsets (works on this laptop GPU) --------

/// True when NVML exposes readable/writable P0 clock offsets for both the
/// graphics core and memory (re-verified on GTX 1070 Max-Q / 582.78 / 90 W vBIOS).
pub fn gpu_clock_offsets_supported() -> bool {
    let Ok((api, device)) = require_device() else {
        return false;
    };
    offsets_probe(api, device).is_some()
}

/// Returns `((core_min, core_max), (mem_min, mem_max))` offsets in MHz.
pub fn gpu_clock_offset_limits() -> Option<((i32, i32), (i32, i32))> {
    let (api, device) = require_device().ok()?;
    let (core, mem) = offsets_probe(api, device)?;
    Some((
        (core.min_clock_offset_mhz, core.max_clock_offset_mhz),
        (mem.min_clock_offset_mhz, mem.max_clock_offset_mhz),
    ))
}

/// Returns the currently applied P0 `(core, mem)` offsets in MHz.
pub fn get_gpu_clock_offsets() -> Option<(i32, i32)> {
    let (api, device) = require_device().ok()?;
    let (core, mem) = offsets_probe(api, device)?;
    Some((core.clock_offset_mhz, mem.clock_offset_mhz))
}

/// Applies relative core/memory clock offsets (MHz) at P0 via
/// nvmlDeviceSetClockOffsets.  Values are validated against the NVML-reported
/// min/max offsets; both are applied atomically (core is rolled back if the
/// memory write fails).
pub fn apply_gpu_clock_offsets(core_offset_mhz: i32, mem_offset_mhz: i32) -> Result<(), String> {
    let (api, device) = require_device()?;
    let (core, mem) = offsets_probe(api, device).ok_or_else(|| {
        "当前 NVML/GPU 不支持频率偏移接口（nvmlDeviceGetClockOffsets 不可用）".to_string()
    })?;

    if core_offset_mhz < core.min_clock_offset_mhz
        || core_offset_mhz > core.max_clock_offset_mhz
    {
        return Err(format!(
            "核心频率偏移 {:+} MHz 超出允许范围 {}..{:+} MHz",
            core_offset_mhz, core.min_clock_offset_mhz, core.max_clock_offset_mhz
        ));
    }
    if mem_offset_mhz < mem.min_clock_offset_mhz || mem_offset_mhz > mem.max_clock_offset_mhz {
        return Err(format!(
            "显存频率偏移 {:+} MHz 超出允许范围 {}..{:+} MHz",
            mem_offset_mhz, mem.min_clock_offset_mhz, mem.max_clock_offset_mhz
        ));
    }

    set_clock_offset(api, device, NVML_CLOCK_GRAPHICS, core_offset_mhz)
        .map_err(|rc| nvml_error("设置核心频率偏移", rc))?;
    if let Err(rc) = set_clock_offset(api, device, NVML_CLOCK_MEM, mem_offset_mhz) {
        // Roll back the core offset so a failed call never leaves a
        // half-applied overclock behind.
        let _ = set_clock_offset(api, device, NVML_CLOCK_GRAPHICS, core.clock_offset_mhz);
        return Err(nvml_error("设置显存频率偏移", rc));
    }
    Ok(())
}

/// Resets both P0 clock offsets to 0 MHz.
pub fn reset_gpu_clock_offsets() -> Result<(), String> {
    let (api, device) = require_device()?;
    if offsets_probe(api, device).is_none() {
        return Err("当前 NVML/GPU 不支持频率偏移接口，无需重置".to_string());
    }
    reset_offsets_inner(api, device)
}

fn reset_offsets_inner(api: &NvmlApi, device: *mut c_void) -> Result<(), String> {
    let mut errors: Vec<String> = Vec::new();
    if let Err(rc) = set_clock_offset(api, device, NVML_CLOCK_GRAPHICS, 0) {
        errors.push(nvml_error("恢复核心频率偏移", rc));
    }
    if let Err(rc) = set_clock_offset(api, device, NVML_CLOCK_MEM, 0) {
        errors.push(nvml_error("恢复显存频率偏移", rc));
    }
    if errors.is_empty() {
        Ok(())
    } else {
        Err(errors.join("；"))
    }
}

/// Resets every GPU control that this machine/driver actually supports:
/// clock offsets, clock lock (if supported) and power limit (if supported).
pub fn reset_all() -> Result<(), String> {
    let (api, device) = require_device()?;
    let mut any = false;
    let mut errors: Vec<String> = Vec::new();

    if offsets_probe(api, device).is_some() {
        any = true;
        if let Err(e) = reset_offsets_inner(api, device) {
            errors.push(e);
        }
    }

    if let Some((core_lo, _core_hi, mem_lo, _mem_hi)) = clock_ranges(api, device) {
        if lock_probe_rc(api, device, core_lo, mem_lo) == NVML_SUCCESS {
            any = true;
            match reset_lock_inner(api, device) {
                Ok(()) => set_applied_lock(None),
                Err(e) => errors.push(e),
            }
        }
    }

    if let Some((_min_mw, default_mw, _max_mw)) = power_limits_mw(api, device) {
        if power_probe_rc(api, device, default_mw) == NVML_SUCCESS {
            any = true;
            if let Err(e) = reset_power_inner(api, device, default_mw) {
                errors.push(e);
            }
        }
    }

    if !any {
        return Err("此 GPU/驱动不支持任何频率或功耗调节，无法执行重置".to_string());
    }
    if errors.is_empty() {
        Ok(())
    } else {
        Err(errors.join("；"))
    }
}
