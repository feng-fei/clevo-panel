//! Intel XTU 风格的 CPU 调优（Clevo / Terrans Force T1000，i7-8750H）。
//!
//! 本机实测结论（详细记录见任务报告）：
//! - Intel XTU SDK / XTU3SERVICE 在本机无法完成初始化：
//!   XtuTuning.Initialize() 在 DependencyResolution.ProcessorMaxRatiotuning
//!   中对空的倍频控件集合调用 Enumerable.Max，抛出 “Sequence contains no elements”，
//!   导致 CoreServer.Init 失败、XTU3SERVICE 启动即退出，WCF Tuning 命名管道从未打开；
//!   ITuningLibrary.GetAvailableControls() 因此返回空集合，XTU SDK 调优路径不可用。
//! - PL1/PL2 可通过 PawnIO 已签名的 IntelMSR 模块直接读写 MSR 0x610
//!   （IA32_PKG_POWER_LIMIT），本机已做 35 W / 60 W 写入并精确恢复 45 W / 68 W 验证。
//! - CPU 倍频上限 MSR 0x1AD（Turbo Ratio Limit）在本机 BIOS 解锁 CPU 超频后可写：
//!   初始值 0x0000272728282929 对应 1..6 核 41/41/40/40/39/39，实测改写 byte0 并恢复成功。
//! - CPU 核心电压偏移走 MSR 0x150 OC Mailbox（cmd 0x10 读 / 0x11 写）：
//!   Coffee Lake 上 Core（平面 0）与 Cache（平面 2）必须同时写入相同偏移才会生效，
//!   且需要写入所有逻辑 CPU；BIOS 中 CFG Lock 与 Overclocking Lock 都设为 Disabled
//!   并保存重启后邮箱才可写。是否可用采用运行时探测，不硬编码支持与否。
//!
//! 所有写入只修改运行时 MSR，不写入注册表/BIOS，重启或睡眠后可能恢复 BIOS 默认值。
//! 所有操作需要进程已提升权限（管理员），且 PawnIO 驱动处于运行状态。

use std::ffi::c_void;
use std::sync::Mutex;
use std::time::Duration;

use windows::core::{w, PCWSTR};
use windows::Win32::Foundation::{CloseHandle, GENERIC_READ, GENERIC_WRITE, HANDLE};
use windows::Win32::Storage::FileSystem::{
    CreateFileW, FILE_ATTRIBUTE_NORMAL, FILE_SHARE_DELETE, FILE_SHARE_READ, FILE_SHARE_WRITE,
    OPEN_EXISTING,
};
use windows::Win32::System::IO::DeviceIoControl;
use windows::Win32::System::Threading::{GetCurrentThread, SetThreadAffinityMask};

// ---------------------------------------------------------------------------
// 公共 API 数据结构
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Default, PartialEq)]
pub struct XtuInfo {
    pub available: bool,
    pub service_running: bool,
    pub cpu_name: Option<String>,
    pub supports_pl: bool,
    pub supports_voltage: bool,
    pub supports_ratio: bool,
    pub pl1_w: Option<f32>,
    pub pl2_w: Option<f32>,
    pub pl1_min_w: Option<f32>,
    pub pl2_max_w: Option<f32>,
    pub default_pl1_w: Option<f32>,
    pub default_pl2_w: Option<f32>,
    pub voltage_offset_mv: Option<i32>,
    pub voltage_offset_min_mv: Option<i32>,
    pub voltage_offset_max_mv: Option<i32>,
    pub ratio_limits: Vec<u8>,
    pub ratio_defaults: Vec<u8>,
    pub ratio_min: Option<u8>,
    pub ratio_max: Option<u8>,
    pub notes: Vec<String>,
}

// 允许的功率范围（适度放宽以支持小幅上调 / 超频，PL2 需不低于 PL1）
const PL1_MIN_W: u32 = 5;
const PL1_MAX_W: u32 = 65;
const PL2_MIN_W: u32 = 5;
const PL2_MAX_W: u32 = 90;

// 电压偏移仅开放降压范围
const VOLTAGE_MIN_MV: i32 = -200;
const VOLTAGE_MAX_MV: i32 = 0;

// CPU 倍频上限范围（x100 MHz = 0.8..5.0 GHz）
const RATIO_MIN: u8 = 8;
const RATIO_MAX: u8 = 50;

// ---------------------------------------------------------------------------
// PawnIO MSR 访问（复用项目已有的已签名 IntelMSR 模块）
// ---------------------------------------------------------------------------

const LOAD: u32 = (41394 << 16) | (0x821 << 2);
const EXECUTE: u32 = (41394 << 16) | (0x841 << 2);
const MSR_MODULE: &[u8] = include_bytes!("../modules/IntelMSR.bin");

const MSR_OC_MAILBOX: u32 = 0x150;
const MSR_RAPL_POWER_UNIT: u32 = 0x606;
const MSR_PKG_POWER_LIMIT: u32 = 0x610;
const MSR_TURBO_RATIO_LIMIT: u32 = 0x1AD;

const OC_CMD_READ: u32 = 0x10;
const OC_CMD_WRITE: u32 = 0x11;
const OC_BUSY: u64 = 1u64 << 63;
const OC_PLANE_CORE: u32 = 0;
const OC_PLANE_CACHE: u32 = 2;

const PL1_FIELD: u64 = 0x7FFF;
const PL2_FIELD: u64 = 0x7FFF << 32;
const PL_LIMIT_MASK: u64 = PL1_FIELD | PL2_FIELD;
const PL1_ENABLE: u64 = 1u64 << 15;
const PL2_ENABLE: u64 = 1u64 << 47;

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
    fn open() -> Result<Self, String> {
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
        .map_err(|e| {
            format!(
                "无法打开 PawnIO 设备（需要管理员权限，且 PawnIO 驱动需处于运行状态；错误码 {}）",
                e.code().0
            )
        })?;

        let mut returned = 0u32;
        if let Err(e) = unsafe {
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
        } {
            unsafe {
                let _ = CloseHandle(device);
            }
            return Err(format!("加载 PawnIO IntelMSR 模块失败（错误码 {}）", e.code().0));
        }
        Ok(Self { device })
    }

    fn read(&self, register: u32) -> Result<u64, String> {
        let mut request = [0u64; 8];
        let name = unsafe { std::slice::from_raw_parts_mut(request.as_mut_ptr().cast::<u8>(), 32) };
        name[..14].copy_from_slice(b"ioctl_read_msr");
        request[4] = register as u64;

        let mut output = [0u64; 1];
        let mut returned = 0u32;
        unsafe {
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
        .map_err(|e| format!("读取 MSR 0x{register:X} 失败（错误码 {}）", e.code().0))?;
        if returned != 8 {
            return Err(format!("读取 MSR 0x{register:X} 返回长度异常（{returned} 字节）"));
        }
        Ok(output[0])
    }

    fn write(&self, register: u32, value: u64) -> Result<(), String> {
        let mut request = [0u64; 8];
        let name = unsafe { std::slice::from_raw_parts_mut(request.as_mut_ptr().cast::<u8>(), 32) };
        name[..15].copy_from_slice(b"ioctl_write_msr");
        request[4] = register as u64;
        request[5] = value;

        unsafe {
            DeviceIoControl(
                self.device,
                EXECUTE,
                Some(request.as_ptr().cast()),
                48,
                None,
                0,
                None,
                None,
            )
        }
        .map_err(|e| format!("写入 MSR 0x{register:X} 失败（错误码 {}）", e.code().0))?;
        Ok(())
    }
}

// ---------------------------------------------------------------------------
// 数值换算
// ---------------------------------------------------------------------------

fn power_unit_from_rapl(raw: u64) -> f32 {
    // MSR_RAPL_POWER_UNIT bits 3:0 = 2^-n 瓦
    let exp = (raw & 0xF) as u32;
    1.0 / ((1u32 << exp) as f32)
}

fn decode_pl(raw: u64, unit: f32) -> (f32, f32) {
    let pl1 = (raw & PL1_FIELD) as f32 * unit;
    let pl2 = ((raw >> 32) & PL1_FIELD) as f32 * unit;
    (pl1, pl2)
}

fn decode_offset_raw(data: u32) -> i32 {
    // MSR 0x150 data bits 31:21 = S11.0.10V 电压偏移
    let bits = ((data >> 21) & 0x7FF) as i32;
    if bits >= 1024 {
        bits - 2048
    } else {
        bits
    }
}

fn offset_raw_to_mv(raw: i32) -> i32 {
    (raw as f32 * 1000.0 / 1024.0).round() as i32
}

fn mv_to_offset_raw(mv: i32) -> i32 {
    (mv as f32 * 1024.0 / 1000.0).round() as i32
}

fn decode_ratios(raw: u64) -> [u8; 6] {
    let mut out = [0u8; 6];
    for (i, b) in out.iter_mut().enumerate() {
        *b = ((raw >> (i * 8)) & 0xFF) as u8;
    }
    out
}

fn encode_ratios(orig: u64, ratios: &[u8; 6]) -> u64 {
    let mut low: u64 = 0;
    for (i, r) in ratios.iter().enumerate() {
        low |= (*r as u64) << (i * 8);
    }
    // 保留 bytes 6..7（reserved），只替换低 6 字节
    (orig & !0x0000_FFFF_FFFF_FFFF) | low
}

fn fmt_ratios(r: &[u8; 6]) -> String {
    r.iter()
        .map(|v| v.to_string())
        .collect::<Vec<_>>()
        .join("/")
}

// ---------------------------------------------------------------------------
// Intel OC Mailbox（MSR 0x150）
// ---------------------------------------------------------------------------

fn logical_cpu_count() -> usize {
    std::thread::available_parallelism()
        .map(|n| n.get())
        .unwrap_or(1)
        .clamp(1, 64)
}

/// 在每个逻辑 CPU 上依次执行 f，并把当前线程的亲和性恢复原状。
/// Intel FIVR 电压偏移按核心维护，Linux undervolt / ThrottleStop 都会写入所有逻辑 CPU。
fn on_all_cpus_indexed<T>(
    mut f: impl FnMut(usize) -> Result<T, String>,
) -> Result<Vec<T>, String> {
    let handle = unsafe { GetCurrentThread() };
    let n = logical_cpu_count();
    let mut results = Vec::with_capacity(n);
    for cpu in 0..n {
        let Some(mask) = 1usize.checked_shl(cpu as u32) else {
            break;
        };
        let prev = unsafe { SetThreadAffinityMask(handle, mask) };
        if prev == 0 {
            if cpu == 0 {
                return f(0).map(|v| vec![v]);
            }
            continue;
        }
        let result = f(cpu);
        unsafe {
            let _ = SetThreadAffinityMask(handle, prev);
        }
        results.push(result?);
    }
    Ok(results)
}

fn on_all_cpus<T>(mut f: impl FnMut() -> Result<T, String>) -> Result<Vec<T>, String> {
    on_all_cpus_indexed(|_| f())
}

fn oc_wait_idle(msr: &Msr) -> Result<u64, String> {
    for _ in 0..100 {
        let v = msr.read(MSR_OC_MAILBOX)?;
        if (v & OC_BUSY) == 0 {
            return Ok(v);
        }
        std::thread::sleep(Duration::from_millis(5));
    }
    Err("Intel OC Mailbox 忙超时".to_string())
}

fn oc_command(msr: &Msr, cmd: u32, plane: u32, data: u32) -> Result<u32, String> {
    let _ = oc_wait_idle(msr)?;
    // 高 32 位：bit63=1 触发命令，bit36=1，bit32=写标志(由 cmd 0x10/0x11 给出)，
    // bits 42:40 = 电压平面号（对应高 32 位 bits 10:8）。
    let iface = cmd | ((plane & 0x7) << 8) | (1u32 << 31);
    let value = ((iface as u64) << 32) | data as u64;
    msr.write(MSR_OC_MAILBOX, value)?;
    let v = oc_wait_idle(msr)?;
    // 响应低 32 位 bits 31:21 为电压偏移字段，bits 42:40 为平面号。
    Ok(v as u32)
}

fn oc_read_plane_raw(msr: &Msr, plane: u32) -> Result<i32, String> {
    let resp = oc_command(msr, OC_CMD_READ, plane, 0)?;
    Ok(decode_offset_raw(resp))
}

fn oc_write_plane_raw(msr: &Msr, plane: u32, raw: i32) -> Result<(), String> {
    let data = ((raw as u32) & 0x7FF) << 21;
    oc_command(msr, OC_CMD_WRITE, plane, data).map(|_| ())
}

fn oc_read_all(msr: &Msr, plane: u32) -> Result<Vec<i32>, String> {
    on_all_cpus(|| oc_read_plane_raw(msr, plane))
}

fn oc_write_all(msr: &Msr, plane: u32, raw: i32) -> Result<(), String> {
    on_all_cpus(|| oc_write_plane_raw(msr, plane, raw)).map(|_| ())
}

/// 把某个平面恢复到给定的每 CPU 原始编码，并逐 CPU 读回确认（最多重试 3 次）。
fn oc_restore_plane(msr: &Msr, plane: u32, values: &[i32]) -> bool {
    for _ in 0..3 {
        let attempt = on_all_cpus_indexed(|cpu| {
            let raw = values
                .get(cpu)
                .copied()
                .or_else(|| values.last().copied())
                .unwrap_or(0);
            oc_write_plane_raw(msr, plane, raw)?;
            let rb = oc_read_plane_raw(msr, plane)?;
            if rb != raw {
                return Err(format!("恢复电压偏移失败（写入 {raw}，读回 {rb}）"));
            }
            Ok(())
        });
        if attempt.is_ok() {
            return true;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    false
}

// ---------------------------------------------------------------------------
// 启动默认值缓存与能力探测
// ---------------------------------------------------------------------------

#[derive(Clone)]
struct Defaults {
    pl_raw: u64,
    pl1_w: f32,
    pl2_w: f32,
    power_unit: f32,
    voltage_core_orig: Vec<i32>,
    voltage_cache_orig: Vec<i32>,
    voltage_offset_orig_mv: i32,
    voltage_supported: bool,
    ratio_orig_raw: u64,
    ratio_orig_bytes: [u8; 6],
    ratio_supported: bool,
}

static DEFAULTS: Mutex<Option<Defaults>> = Mutex::new(None);

fn lock_defaults() -> std::sync::MutexGuard<'static, Option<Defaults>> {
    DEFAULTS.lock().unwrap_or_else(|e| e.into_inner())
}

/// 首次成功访问 MSR 时缓存启动默认值，并做一次极小的可逆电压写入能力探测。
fn ensure_defaults(msr: &Msr) -> Result<Defaults, String> {
    if let Some(d) = lock_defaults().as_ref() {
        return Ok(d.clone());
    }

    let rapl = msr.read(MSR_RAPL_POWER_UNIT)?;
    let power_unit = power_unit_from_rapl(rapl);
    if !(power_unit > 0.0 && power_unit.is_finite()) {
        return Err("RAPL 功率单位无效，无法解析功率墙".to_string());
    }

    let pl_raw = msr.read(MSR_PKG_POWER_LIMIT)?;
    let (pl1_w, pl2_w) = decode_pl(pl_raw, power_unit);

    let cpu_count = logical_cpu_count();
    let core_orig =
        oc_read_all(msr, OC_PLANE_CORE).unwrap_or_else(|_| vec![0; cpu_count]);
    let cache_orig =
        oc_read_all(msr, OC_PLANE_CACHE).unwrap_or_else(|_| vec![0; cpu_count]);
    let voltage_offset_orig_mv =
        offset_raw_to_mv(core_orig.first().copied().unwrap_or(0));
    let test_raw = mv_to_offset_raw(-8);
    let mut voltage_supported = false;
    if !core_orig.is_empty() {
        let write_ok = oc_write_all(msr, OC_PLANE_CORE, test_raw).is_ok()
            && oc_write_all(msr, OC_PLANE_CACHE, test_raw).is_ok();
        if write_ok {
            let core_rb = oc_read_all(msr, OC_PLANE_CORE).ok();
            let cache_rb = oc_read_all(msr, OC_PLANE_CACHE).ok();
            let core_ok = core_rb
                .as_ref()
                .map(|v| !v.is_empty() && v.iter().all(|&x| x == test_raw))
                .unwrap_or(false);
            let cache_ok = cache_rb
                .as_ref()
                .map(|v| !v.is_empty() && v.iter().all(|&x| x == test_raw))
                .unwrap_or(false);
            voltage_supported = core_ok && cache_ok;
        }
        // 无论探测是否成功，都恢复 Core 与 Cache 的原始值并逐 CPU 确认
        let core_restored = oc_restore_plane(msr, OC_PLANE_CORE, &core_orig);
        let cache_restored = oc_restore_plane(msr, OC_PLANE_CACHE, &cache_orig);
        if !core_restored || !cache_restored {
            voltage_supported = false;
        }
    }

    let (ratio_orig_raw, ratio_orig_bytes, ratio_supported) =
        match msr.read(MSR_TURBO_RATIO_LIMIT) {
            Ok(orig) => {
                let orig_bytes = decode_ratios(orig);
                let mut writable = false;
                if orig_bytes[0] < 0xF0 {
                    let temp = (orig & !0xFFu64) | ((orig_bytes[0] as u64) + 1);
                    if msr.write(MSR_TURBO_RATIO_LIMIT, temp).is_ok() {
                        if let Ok(rb) = msr.read(MSR_TURBO_RATIO_LIMIT) {
                            writable = rb == temp;
                        }
                    }
                    // 无论探测是否成功，都恢复原始值并确认恢复（最多重试 3 次）
                    let mut restored = false;
                    for _ in 0..3 {
                        if msr.write(MSR_TURBO_RATIO_LIMIT, orig).is_ok() {
                            if let Ok(rb) = msr.read(MSR_TURBO_RATIO_LIMIT) {
                                if rb == orig {
                                    restored = true;
                                    break;
                                }
                            }
                        }
                        std::thread::sleep(Duration::from_millis(10));
                    }
                    if !restored {
                        writable = false;
                    }
                }
                (orig, orig_bytes, writable)
            }
            Err(_) => (0, [0u8; 6], false),
        };

    let defaults = Defaults {
        pl_raw,
        pl1_w,
        pl2_w,
        power_unit,
        voltage_core_orig: core_orig,
        voltage_cache_orig: cache_orig,
        voltage_offset_orig_mv,
        voltage_supported,
        ratio_orig_raw,
        ratio_orig_bytes,
        ratio_supported,
    };
    *lock_defaults() = Some(defaults.clone());
    Ok(defaults)
}

// ---------------------------------------------------------------------------
// XTU3SERVICE 状态（不依赖 Win32_System_Services feature，直接调用 advapi32）
// ---------------------------------------------------------------------------

#[repr(C)]
struct ServiceStatus {
    service_type: u32,
    current_state: u32,
    controls_accepted: u32,
    win32_exit_code: u32,
    service_specific_exit_code: u32,
    check_point: u32,
    wait_hint: u32,
}

#[link(name = "advapi32")]
extern "system" {
    fn OpenSCManagerW(
        machine_name: PCWSTR,
        database_name: PCWSTR,
        desired_access: u32,
    ) -> *mut c_void;
    fn OpenServiceW(
        service_manager: *mut c_void,
        service_name: PCWSTR,
        desired_access: u32,
    ) -> *mut c_void;
    fn QueryServiceStatus(
        service: *mut c_void,
        status: *mut ServiceStatus,
    ) -> i32;
    fn CloseServiceHandle(handle: *mut c_void) -> i32;
}

fn xtu_service_running() -> bool {
    const SC_MANAGER_CONNECT: u32 = 0x0001;
    const SERVICE_QUERY_STATUS: u32 = 0x0004;
    const SERVICE_RUNNING: u32 = 4;

    unsafe {
        let scm = OpenSCManagerW(PCWSTR::null(), PCWSTR::null(), SC_MANAGER_CONNECT);
        if scm.is_null() {
            return false;
        }
        let svc = OpenServiceW(scm, w!("XTU3SERVICE"), SERVICE_QUERY_STATUS);
        let mut running = false;
        if !svc.is_null() {
            let mut status = ServiceStatus {
                service_type: 0,
                current_state: 0,
                controls_accepted: 0,
                win32_exit_code: 0,
                service_specific_exit_code: 0,
                check_point: 0,
                wait_hint: 0,
            };
            if QueryServiceStatus(svc, &mut status) != 0 {
                running = status.current_state == SERVICE_RUNNING;
            }
            let _ = CloseServiceHandle(svc);
        }
        let _ = CloseServiceHandle(scm);
        running
    }
}

// ---------------------------------------------------------------------------
// CPU 型号
// ---------------------------------------------------------------------------

fn cpu_brand_string() -> Option<String> {
    #[cfg(target_arch = "x86_64")]
    unsafe {
        use std::arch::x86_64::__cpuid;
        let mut bytes = Vec::with_capacity(48);
        for leaf in [0x8000_0002u32, 0x8000_0003, 0x8000_0004] {
            let v = __cpuid(leaf);
            for reg in [v.eax, v.ebx, v.ecx, v.edx] {
                bytes.extend_from_slice(&reg.to_le_bytes());
            }
        }
        let s = String::from_utf8_lossy(&bytes)
            .trim_matches(|c: char| c == '\0' || c.is_whitespace())
            .to_string();
        if s.is_empty() {
            None
        } else {
            Some(s)
        }
    }
    #[cfg(not(target_arch = "x86_64"))]
    {
        None
    }
}

// ---------------------------------------------------------------------------
// 信息读取
// ---------------------------------------------------------------------------

fn build_info() -> XtuInfo {
    let service_running = xtu_service_running();
    let cpu_name = cpu_brand_string();
    let mut notes: Vec<String> = Vec::new();
    let mut info = XtuInfo {
        available: false,
        service_running,
        cpu_name,
        ..Default::default()
    };

    if service_running {
        notes.push("XTU3SERVICE 正在运行；本模块直接通过 PawnIO MSR 读写，不依赖 XTU SDK。".to_string());
    } else {
        notes.push("XTU3SERVICE 未运行；本模块直接通过 PawnIO MSR 读写，不依赖 XTU SDK。".to_string());
    }

    let msr = match Msr::open() {
        Ok(m) => m,
        Err(e) => {
            notes.push(e);
            notes.push("CPU 调优不可用：需要以管理员身份运行，并确保 PawnIO 驱动处于运行状态。".to_string());
            info.notes = notes;
            return info;
        }
    };

    let defaults = match ensure_defaults(&msr) {
        Ok(d) => d,
        Err(e) => {
            notes.push(format!("读取 CPU 功率/电压寄存器失败：{e}"));
            info.notes = notes;
            return info;
        }
    };

    let power_unit = msr
        .read(MSR_RAPL_POWER_UNIT)
        .map(power_unit_from_rapl)
        .ok()
        .filter(|u| *u > 0.0 && u.is_finite())
        .unwrap_or(defaults.power_unit);

    let current_raw = match msr.read(MSR_PKG_POWER_LIMIT) {
        Ok(v) => v,
        Err(e) => {
            notes.push(format!("读取 MSR 0x610 失败：{e}"));
            info.notes = notes;
            return info;
        }
    };

    let (pl1_w, pl2_w) = decode_pl(current_raw, power_unit);
    let pl_locked = ((current_raw >> 63) & 1) != 0;
    let supports_pl = !pl_locked;

    let voltage_offset_mv = oc_read_all(&msr, OC_PLANE_CORE)
        .ok()
        .and_then(|v| v.first().copied())
        .map(offset_raw_to_mv);
    let supports_voltage = defaults.voltage_supported;

    let ratio_limits: Vec<u8> = match msr.read(MSR_TURBO_RATIO_LIMIT) {
        Ok(raw) => decode_ratios(raw).to_vec(),
        Err(e) => {
            notes.push(format!("读取 MSR 0x1AD 倍频上限失败：{e}"));
            Vec::new()
        }
    };
    let ratio_defaults: Vec<u8> = if defaults.ratio_orig_raw != 0 || defaults.ratio_supported {
        defaults.ratio_orig_bytes.to_vec()
    } else {
        Vec::new()
    };
    let supports_ratio = defaults.ratio_supported;

    info.available = true;
    info.supports_pl = supports_pl;
    info.supports_voltage = supports_voltage;
    info.supports_ratio = supports_ratio;
    info.pl1_w = Some(pl1_w);
    info.pl2_w = Some(pl2_w);
    if supports_pl {
        info.pl1_min_w = Some(PL1_MIN_W as f32);
        info.pl2_max_w = Some(PL2_MAX_W as f32);
    }
    info.default_pl1_w = Some(defaults.pl1_w);
    info.default_pl2_w = Some(defaults.pl2_w);
    info.voltage_offset_mv = voltage_offset_mv;
    if supports_voltage {
        info.voltage_offset_min_mv = Some(VOLTAGE_MIN_MV);
        info.voltage_offset_max_mv = Some(VOLTAGE_MAX_MV);
    }
    info.ratio_limits = ratio_limits;
    info.ratio_defaults = ratio_defaults;
    if supports_ratio {
        info.ratio_min = Some(RATIO_MIN);
        info.ratio_max = Some(RATIO_MAX);
    }

    if supports_pl {
        notes.push(format!(
            "CPU 功率墙通过 PawnIO MSR 0x610 直接读写：当前 PL1 {:.0} W / PL2 {:.0} W，启动默认 {:.0} W / {:.0} W；允许范围 PL1 {}~{} W、PL2 {}~{} W，且要求 PL2 ≥ PL1。",
            pl1_w, pl2_w, defaults.pl1_w, defaults.pl2_w, PL1_MIN_W, PL1_MAX_W, PL2_MIN_W, PL2_MAX_W
        ));
    } else {
        notes.push("MSR 0x610 锁定位（bit63）已置位，功率墙只读。".to_string());
    }

    if supports_voltage {
        notes.push(format!(
            "CPU 核心电压偏移通过 MSR 0x150 OC Mailbox 读写（Coffee Lake Core+Cache 双平面、所有逻辑 CPU），允许范围 {}~{} mV（仅降压；建议从 -50/-80 mV 逐步测试，-200 mV 属极限设置，可能不稳定/蓝屏/无法开机，重启即可恢复默认）。",
            VOLTAGE_MIN_MV, VOLTAGE_MAX_MV
        ));
    } else {
        notes.push("当前 BIOS/固件未开放 MSR 0x150 OC Mailbox（写入探测读回 0 mV）。请在 BIOS 中把 CFG Lock 与 Overclocking Lock 都设为 Disabled，保存后重启；两项都关闭后仍不可写则说明该 BIOS/微码已在固件层锁死降压。".to_string());
    }

    if supports_ratio {
        let cur_txt = if info.ratio_limits.len() == 6 {
            let arr: [u8; 6] = [
                info.ratio_limits[0],
                info.ratio_limits[1],
                info.ratio_limits[2],
                info.ratio_limits[3],
                info.ratio_limits[4],
                info.ratio_limits[5],
            ];
            fmt_ratios(&arr)
        } else {
            "—".to_string()
        };
        notes.push(format!(
            "CPU 倍频上限通过 MSR 0x1AD（OS Turbo Ratio Limit）直接读写：1..6 核当前 {}（39=3.9 GHz），允许范围 {}..={}；倍频超频仅在 BIOS 解锁并生效时可用（本机已验证），修改仅本次运行有效，重启恢复。",
            cur_txt, RATIO_MIN, RATIO_MAX
        ));
    } else {
        notes.push("CPU 倍频上限当前不可写（MSR 0x1AD 写入探测失败或 BIOS 锁定）；倍频超频仅在 BIOS 解锁并生效时可用（本机已验证），需在 BIOS 开启 CPU 超频 / SupportCPUOC。".to_string());
    }
    notes.push("CPU 功率墙、倍频上限与电压偏移修改仅作用于当前 Windows 会话，不写入 BIOS/注册表，重启或睡眠后可能恢复 BIOS 默认值。".to_string());

    info.notes = notes;
    info
}

pub fn probe() -> XtuInfo {
    build_info()
}

pub fn refresh() -> XtuInfo {
    build_info()
}

// ---------------------------------------------------------------------------
// 写入操作
// ---------------------------------------------------------------------------

pub fn set_power_limits(pl1_w: u32, pl2_w: u32) -> Result<(), String> {
    if !(PL1_MIN_W..=PL1_MAX_W).contains(&pl1_w) {
        return Err(format!(
            "PL1 超出允许范围（{}~{} W，当前请求 {} W）",
            PL1_MIN_W, PL1_MAX_W, pl1_w
        ));
    }
    if !(PL2_MIN_W..=PL2_MAX_W).contains(&pl2_w) {
        return Err(format!(
            "PL2 超出允许范围（{}~{} W，当前请求 {} W）",
            PL2_MIN_W, PL2_MAX_W, pl2_w
        ));
    }
    if pl2_w < pl1_w {
        return Err(format!(
            "PL2（{} W）不能低于 PL1（{} W），请调高 PL2 或降低 PL1",
            pl2_w, pl1_w
        ));
    }

    let msr = Msr::open()?;
    let defaults = ensure_defaults(&msr)?;
    let unit = defaults.power_unit;

    let current = msr.read(MSR_PKG_POWER_LIMIT)?;
    if ((current >> 63) & 1) != 0 {
        return Err("MSR 0x610 功率墙已锁定（bit63=1），无法修改".to_string());
    }

    let q1 = (pl1_w as f32 / unit).round() as i64;
    let q2 = (pl2_w as f32 / unit).round() as i64;
    if !(1..=0x7FFF).contains(&q1) || !(1..=0x7FFF).contains(&q2) {
        return Err("功率墙编码超出 MSR 0x610 字段范围".to_string());
    }

    let new_raw = (current & !PL_LIMIT_MASK)
        | (q1 as u64)
        | (q2 as u64) << 32
        | PL1_ENABLE
        | PL2_ENABLE;

    msr.write(MSR_PKG_POWER_LIMIT, new_raw)
        .map_err(|e| format!("写入功率墙失败：{e}"))?;

    let rb = msr.read(MSR_PKG_POWER_LIMIT)?;
    let rb_q1 = (rb & PL1_FIELD) as i64;
    let rb_q2 = ((rb >> 32) & PL1_FIELD) as i64;
    if rb_q1 != q1
        || rb_q2 != q2
        || ((rb >> 63) & 1) != 0
        || (rb & PL1_ENABLE) == 0
        || (rb & PL2_ENABLE) == 0
    {
        let _ = msr.write(MSR_PKG_POWER_LIMIT, current);
        let (r1, r2) = decode_pl(rb, unit);
        return Err(format!(
            "写入功率墙后读回校验失败（读回 PL1 {:.3} W / PL2 {:.3} W），已尝试恢复原值",
            r1, r2
        ));
    }
    Ok(())
}

pub fn reset_power_limits() -> Result<(), String> {
    let msr = Msr::open()?;
    let defaults = ensure_defaults(&msr)?;
    if ((defaults.pl_raw >> 63) & 1) != 0 {
        return Err("启动默认功率墙为锁定状态（bit63=1），无法恢复".to_string());
    }
    msr.write(MSR_PKG_POWER_LIMIT, defaults.pl_raw)
        .map_err(|e| format!("恢复默认功率墙失败：{e}"))?;
    let rb = msr.read(MSR_PKG_POWER_LIMIT)?;
    if rb != defaults.pl_raw {
        let current = msr.read(MSR_PKG_POWER_LIMIT).unwrap_or(rb);
        let _ = msr.write(MSR_PKG_POWER_LIMIT, defaults.pl_raw);
        let (c1, c2) = decode_pl(current, defaults.power_unit);
        return Err(format!(
            "恢复默认功率墙后读回不一致（当前 PL1 {:.3} W / PL2 {:.3} W）",
            c1, c2
        ));
    }
    Ok(())
}

pub fn set_turbo_ratios(ratios: &[u8; 6]) -> Result<(), String> {
    for (i, &r) in ratios.iter().enumerate() {
        if !(RATIO_MIN..=RATIO_MAX).contains(&r) {
            return Err(format!(
                "{} 核倍频上限 {} 超出允许范围（{}..={}，即 {:.1}..{:.1} GHz）",
                i + 1,
                r,
                RATIO_MIN,
                RATIO_MAX,
                RATIO_MIN as f32 / 10.0,
                RATIO_MAX as f32 / 10.0
            ));
        }
    }

    let msr = Msr::open()?;
    let defaults = ensure_defaults(&msr)?;
    if !defaults.ratio_supported {
        return Err(format!(
            "当前 BIOS/MSR 不允许写入倍频上限（MSR 0x1AD 写入探测失败，当前读回 {}，需 BIOS 解锁 CPU 超频）",
            fmt_ratios(&decode_ratios(msr.read(MSR_TURBO_RATIO_LIMIT).unwrap_or(defaults.ratio_orig_raw)))
        ));
    }

    let orig = msr.read(MSR_TURBO_RATIO_LIMIT)?;
    let new_raw = encode_ratios(orig, ratios);
    msr.write(MSR_TURBO_RATIO_LIMIT, new_raw)
        .map_err(|e| format!("写入倍频上限失败：{e}"))?;
    let rb = msr.read(MSR_TURBO_RATIO_LIMIT)?;
    let actual = decode_ratios(rb);
    if actual != *ratios {
        let _ = msr.write(MSR_TURBO_RATIO_LIMIT, orig);
        return Err(format!(
            "写入倍频上限后读回校验失败（请求 {}，实际 {}），已尝试恢复原值",
            fmt_ratios(ratios),
            fmt_ratios(&actual)
        ));
    }
    Ok(())
}

pub fn reset_turbo_ratios() -> Result<(), String> {
    let msr = Msr::open()?;
    let defaults = ensure_defaults(&msr)?;
    if !defaults.ratio_supported {
        return Err(format!(
            "当前 BIOS/MSR 不允许写入倍频上限（MSR 0x1AD 写入探测失败，默认 {}），无法恢复默认倍频",
            fmt_ratios(&defaults.ratio_orig_bytes)
        ));
    }
    msr.write(MSR_TURBO_RATIO_LIMIT, defaults.ratio_orig_raw)
        .map_err(|e| format!("恢复默认倍频上限失败：{e}"))?;
    let rb = msr.read(MSR_TURBO_RATIO_LIMIT)?;
    let actual = decode_ratios(rb);
    if actual != defaults.ratio_orig_bytes {
        let _ = msr.write(MSR_TURBO_RATIO_LIMIT, defaults.ratio_orig_raw);
        return Err(format!(
            "恢复默认倍频上限后读回不一致（默认 {}，实际 {}），已尝试重新恢复",
            fmt_ratios(&defaults.ratio_orig_bytes),
            fmt_ratios(&actual)
        ));
    }
    Ok(())
}

pub fn set_voltage_offset_mv(offset_mv: i32) -> Result<(), String> {
    if !(VOLTAGE_MIN_MV..=VOLTAGE_MAX_MV).contains(&offset_mv) {
        return Err(format!(
            "电压偏移超出允许范围（{}~{} mV，仅允许降压，当前请求 {} mV）",
            VOLTAGE_MIN_MV, VOLTAGE_MAX_MV, offset_mv
        ));
    }

    let msr = Msr::open()?;
    let defaults = ensure_defaults(&msr)?;
    if !defaults.voltage_supported {
        return Err(format!(
            "CPU 核心电压偏移当前被 BIOS/固件锁定（MSR 0x150 写入未生效，读回 {} mV）。请在 BIOS 中把 CFG Lock 和 Overclocking Lock 都设为 Disabled，保存并重启后再试。",
            defaults.voltage_offset_orig_mv
        ));
    }

    let current_core = oc_read_all(&msr, OC_PLANE_CORE)?;
    let current_cache = oc_read_all(&msr, OC_PLANE_CACHE)?;
    let target_raw = mv_to_offset_raw(offset_mv);

    let result = (|| {
        oc_write_all(&msr, OC_PLANE_CORE, target_raw)?;
        oc_write_all(&msr, OC_PLANE_CACHE, target_raw)?;
        let core_rb = oc_read_all(&msr, OC_PLANE_CORE)?;
        let cache_rb = oc_read_all(&msr, OC_PLANE_CACHE)?;
        let core_ok = !core_rb.is_empty() && core_rb.iter().all(|&v| v == target_raw);
        let cache_ok = !cache_rb.is_empty() && cache_rb.iter().all(|&v| v == target_raw);
        if !core_ok || !cache_ok {
            return Err(format!(
                "写入电压偏移后读回校验失败（请求 {} mV，Core 读回 {} mV，Cache 读回 {} mV）",
                offset_mv,
                core_rb.first().copied().map(offset_raw_to_mv).unwrap_or(0),
                cache_rb.first().copied().map(offset_raw_to_mv).unwrap_or(0)
            ));
        }
        Ok(())
    })();

    if result.is_err() {
        let _ = oc_restore_plane(&msr, OC_PLANE_CORE, &current_core);
        let _ = oc_restore_plane(&msr, OC_PLANE_CACHE, &current_cache);
    }
    result
}

pub fn reset_voltage_offset() -> Result<(), String> {
    let msr = Msr::open()?;
    let defaults = ensure_defaults(&msr)?;
    if !defaults.voltage_supported {
        return Err(format!(
            "CPU 核心电压偏移当前被 BIOS/固件锁定（MSR 0x150 写入未生效，当前读回 {} mV），无法复位；请先在 BIOS 关闭 CFG Lock 和 Overclocking Lock 并保存重启",
            defaults.voltage_offset_orig_mv
        ));
    }

    let core_ok = oc_restore_plane(&msr, OC_PLANE_CORE, &defaults.voltage_core_orig);
    let cache_ok = oc_restore_plane(&msr, OC_PLANE_CACHE, &defaults.voltage_cache_orig);
    if !core_ok || !cache_ok {
        return Err("恢复默认电压偏移后读回不一致（Core/Cache 未能同时恢复）".to_string());
    }
    Ok(())
}
