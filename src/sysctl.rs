#![allow(dead_code)]
//! Windows system controls for Clevo/Terrans Force T1000 (i7-8750H / GTX 1070 Max-Q / HM370).
//!
//! Self-contained, verified on the target machine:
//! - WiFi / Bluetooth radios: Windows Radio API (WinRT `Windows.Devices.Radios.Radio`) driven
//!   through a hidden Windows PowerShell helper (base64 UTF-16LE `-EncodedCommand`). This toggles
//!   the radio while keeping the WLAN adapter enabled, so WiFi reconnects within ~1-2 s (verified:
//!   off -> on -> adapter Up again). No netsh admin-disable and no PnP device disable is needed.
//! - Sleep: powrprof!SetSuspendState(0, 0, 0) via the windows crate (Win32_System_Power).
//!   Runtime NOT tested here (would suspend the session); symbol/compile verified only.
//! - Adaptive brightness + AC/DC display brightness: powrprof PowerRead/PowerWriteAC/DCValueIndex
//!   on the active power scheme (SUB_VIDEO). GUIDs verified on this machine with
//!   `powercfg /q scheme_current SUB_VIDEO`:
//!     SUB_VIDEO             7516b95f-f776-4464-8c53-06167f40cc99
//!     VIDEONORMALLEVEL      aded5e82-b909-4619-9949-f5d71dac0bcb  (显示器亮度, 0-100 %)
//!     ADAPTBRIGHT           fbd9aa66-9553-4097-ba44-ed6e9d65eab8  (启用自适应亮度, 0/1)
//! - Lock workstation: user32!LockWorkStation resolved dynamically (Win32_System_Shutdown
//!   feature is not enabled). Runtime NOT tested here (would interrupt the session).
//! - All external commands use CREATE_NO_WINDOW, a bounded timeout and UTF-8 parsing.

use std::ffi::c_void;
use std::io::Read;
use std::os::windows::process::CommandExt;
use std::process::{Command, Stdio};
use std::sync::Mutex;
use std::time::{Duration, Instant};

use windows::core::{s, w, GUID, PCSTR};
use windows::Win32::Foundation::{FreeLibrary, GetLastError, LocalFree, HLOCAL, HMODULE};
use windows::Win32::System::LibraryLoader::{GetProcAddress, LoadLibraryW};
use windows::Win32::System::Power::{
    PowerGetActiveScheme, PowerReadACValueIndex, PowerReadDCValueIndex, PowerSetActiveScheme,
    PowerWriteACValueIndex, PowerWriteDCValueIndex, SetSuspendState,
};

const CREATE_NO_WINDOW: u32 = 0x0800_0000;
const PS_TIMEOUT: Duration = Duration::from_secs(15);
const RADIO_CACHE_TTL: Duration = Duration::from_millis(1500);

// ---------------------------------------------------------------------------
// Hidden process helper (no console window, bounded wait, UTF-8)
// ---------------------------------------------------------------------------

struct CmdResult {
    exit_code: Option<i32>,
    stdout: Vec<u8>,
    stderr: Vec<u8>,
}

/// Spawn a child with CREATE_NO_WINDOW and wait at most `timeout`; kill it on timeout.
/// Output is assumed small (a few hundred bytes), so pipe buffering cannot deadlock.
fn run_hidden(program: &str, args: &[String], timeout: Duration) -> Result<CmdResult, String> {
    let mut child = Command::new(program)
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .creation_flags(CREATE_NO_WINDOW)
        .spawn()
        .map_err(|e| format!("无法启动 {program}：{e}"))?;
    let mut stdout_pipe = child.stdout.take();
    let mut stderr_pipe = child.stderr.take();
    let started = Instant::now();
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break status,
            Ok(None) => {
                if started.elapsed() >= timeout {
                    let _ = child.kill();
                    let _ = child.wait();
                    return Err(format!("{program} 执行超时（{} 秒）", timeout.as_secs()));
                }
                std::thread::sleep(Duration::from_millis(20));
            }
            Err(e) => {
                let _ = child.kill();
                let _ = child.wait();
                return Err(format!("等待 {program} 退出失败：{e}"));
            }
        }
    };
    let mut stdout = Vec::new();
    let mut stderr = Vec::new();
    if let Some(mut pipe) = stdout_pipe.take() {
        let _ = pipe.read_to_end(&mut stdout);
    }
    if let Some(mut pipe) = stderr_pipe.take() {
        let _ = pipe.read_to_end(&mut stderr);
    }
    Ok(CmdResult {
        exit_code: status.code(),
        stdout,
        stderr,
    })
}

fn base64_encode(data: &[u8]) -> String {
    const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity((data.len() + 2) / 3 * 4);
    let mut i = 0usize;
    while i + 3 <= data.len() {
        let n = ((data[i] as u32) << 16) | ((data[i + 1] as u32) << 8) | (data[i + 2] as u32);
        out.push(TABLE[((n >> 18) & 63) as usize] as char);
        out.push(TABLE[((n >> 12) & 63) as usize] as char);
        out.push(TABLE[((n >> 6) & 63) as usize] as char);
        out.push(TABLE[(n & 63) as usize] as char);
        i += 3;
    }
    let remaining = data.len() - i;
    if remaining == 1 {
        let n = (data[i] as u32) << 16;
        out.push(TABLE[((n >> 18) & 63) as usize] as char);
        out.push(TABLE[((n >> 12) & 63) as usize] as char);
        out.push('=');
        out.push('=');
    } else if remaining == 2 {
        let n = ((data[i] as u32) << 16) | ((data[i + 1] as u32) << 8);
        out.push(TABLE[((n >> 18) & 63) as usize] as char);
        out.push(TABLE[((n >> 12) & 63) as usize] as char);
        out.push(TABLE[((n >> 6) & 63) as usize] as char);
        out.push('=');
    }
    out
}

fn encode_powershell(script: &str) -> String {
    let mut utf16 = Vec::with_capacity(script.len() * 2 + 2);
    for unit in script.encode_utf16() {
        utf16.extend_from_slice(&unit.to_le_bytes());
    }
    base64_encode(&utf16)
}

/// Run a Windows PowerShell script hidden and return its UTF-8 stdout.
/// Script errors are reported by the helper as an `ERR\t<message>` line (exit code 1).
fn run_powershell(script: &str) -> Result<String, String> {
    let args = vec![
        "-NoLogo".to_string(),
        "-NoProfile".to_string(),
        "-NonInteractive".to_string(),
        "-ExecutionPolicy".to_string(),
        "Bypass".to_string(),
        "-EncodedCommand".to_string(),
        encode_powershell(script),
    ];
    let result = run_hidden("powershell", &args, PS_TIMEOUT)?;
    let stdout = String::from_utf8_lossy(&result.stdout)
        .trim_start_matches('\u{feff}')
        .to_string();
    if result.exit_code != Some(0) {
        if let Some(message) = stdout
            .lines()
            .find_map(|line| line.trim_end_matches('\r').strip_prefix("ERR\t"))
            .map(str::trim)
            .filter(|m| !m.is_empty())
        {
            return Err(message.to_string());
        }
        let stderr = String::from_utf8_lossy(&result.stderr).trim().to_string();
        let detail = if !stderr.is_empty() {
            stderr
        } else {
            stdout.trim().to_string()
        };
        return Err(if detail.is_empty() {
            format!(
                "PowerShell 执行失败（退出码 {}）",
                result.exit_code.unwrap_or(-1)
            )
        } else {
            format!("PowerShell 执行失败：{detail}")
        });
    }
    Ok(stdout)
}

// ---------------------------------------------------------------------------
// 1) WiFi + Bluetooth radio switches (WinRT Radio API via hidden PowerShell)
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Default, PartialEq)]
pub struct RadioSwitch {
    pub kind: String, // "wifi" or "bluetooth"
    pub name: String,
    pub on: bool,
}

const RADIO_SCRIPT: &str = r#"
$ProgressPreference = 'SilentlyContinue'
[Console]::OutputEncoding = New-Object System.Text.UTF8Encoding($false)
$ErrorActionPreference = 'Stop'
try {
  Add-Type -AssemblyName System.Runtime.WindowsRuntime
  $asTaskGeneric = ([System.WindowsRuntimeSystemExtensions].GetMethods() | Where-Object { $_.Name -eq 'AsTask' -and $_.GetParameters().Count -eq 1 -and $_.GetParameters()[0].ParameterType.Name -eq 'IAsyncOperation`1' })[0]
  function Await($t, $ty) { $m = $asTaskGeneric.MakeGenericMethod($ty); $nt = $m.Invoke($null, @($t)); $nt.Wait(-1) | Out-Null; $nt.Result }
  [Windows.Devices.Radios.Radio,Windows.Devices.Radios,ContentType=WindowsRuntime] | Out-Null
  [Windows.Devices.Radios.RadioState,Windows.Devices.Radios,ContentType=WindowsRuntime] | Out-Null
  [Windows.Devices.Radios.RadioAccessStatus,Windows.Devices.Radios,ContentType=WindowsRuntime] | Out-Null
  $radios = Await ([Windows.Devices.Radios.Radio]::GetRadiosAsync()) ([System.Collections.Generic.IReadOnlyList[Windows.Devices.Radios.Radio]])
  $kind = '__KIND__'
  $action = '__ACTION__'
  if ($action -eq 'list') {
    foreach ($r in $radios) {
      $n = ([string]$r.Name) -replace "[`t`r`n]+", ' '
      Write-Output ("RADIO`t" + $r.Kind.ToString() + "`t" + $r.State.ToString() + "`t" + $n)
    }
  } else {
    $target = $radios | Where-Object { $_.Kind.ToString() -eq $kind } | Select-Object -First 1
    if ($null -eq $target) { throw ("未找到 " + $kind + " 无线电设备") }
    if ($action -eq 'state') {
      $n = ([string]$target.Name) -replace "[`t`r`n]+", ' '
      Write-Output ("RADIO`t" + $target.Kind.ToString() + "`t" + $target.State.ToString() + "`t" + $n)
    } else {
      $desired = if ($action -eq 'on') { [Windows.Devices.Radios.RadioState]::On } else { [Windows.Devices.Radios.RadioState]::Off }
      $status = Await ($target.SetStateAsync($desired)) ([Windows.Devices.Radios.RadioAccessStatus])
      $now = $target.State.ToString()
      Write-Output ("SET`t" + $status.ToString() + "`t" + $now + "`t" + $target.Name)
    }
  }
} catch {
  $msg = ([string]$_.Exception.Message) -replace "[`r`n`t]+", ' '
  Write-Output ("ERR`t" + $msg)
  exit 1
}
"#;

static RADIO_CACHE: Mutex<Option<(Instant, Vec<RadioSwitch>)>> = Mutex::new(None);

fn radio_kind_key(raw: &str) -> Option<&'static str> {
    match raw {
        "WiFi" => Some("wifi"),
        "Bluetooth" => Some("bluetooth"),
        _ => None,
    }
}

fn parse_radio_list(output: &str) -> Vec<RadioSwitch> {
    let mut switches = Vec::new();
    for line in output.lines() {
        let mut parts = line.trim_end_matches('\r').split('\t');
        if parts.next() != Some("RADIO") {
            continue;
        }
        let Some(kind_raw) = parts.next() else {
            continue;
        };
        let Some(state_raw) = parts.next() else {
            continue;
        };
        let Some(kind) = radio_kind_key(kind_raw.trim()) else {
            continue;
        };
        let name = parts.next().unwrap_or("").trim().to_string();
        let default_name = if kind == "wifi" { "WLAN" } else { "蓝牙" };
        switches.push(RadioSwitch {
            kind: kind.to_string(),
            name: if name.is_empty() {
                default_name.to_string()
            } else {
                name
            },
            on: state_raw.trim() == "On",
        });
    }
    switches
}

fn radio_switches_uncached() -> Vec<RadioSwitch> {
    let script = RADIO_SCRIPT
        .replace("__KIND__", "list")
        .replace("__ACTION__", "list");
    match run_powershell(&script) {
        Ok(output) => parse_radio_list(&output),
        Err(_) => Vec::new(),
    }
}

fn invalidate_radio_cache() {
    if let Ok(mut guard) = RADIO_CACHE.lock() {
        *guard = None;
    }
}

/// Read the state of WiFi and Bluetooth radios via the Windows Radio API.
/// Result is cached for 1.5 s to avoid repeated PowerShell startup when polled;
/// `set_wifi` / `set_bluetooth` invalidate the cache.
/// Returns an empty Vec if the radio list cannot be read.
pub fn radio_switches() -> Vec<RadioSwitch> {
    if let Ok(guard) = RADIO_CACHE.lock() {
        if let Some((at, list)) = guard.as_ref() {
            if at.elapsed() < RADIO_CACHE_TTL {
                return list.clone();
            }
        }
    }
    let list = radio_switches_uncached();
    if let Ok(mut guard) = RADIO_CACHE.lock() {
        *guard = Some((Instant::now(), list.clone()));
    }
    list
}

fn parse_set_result(output: &str) -> Result<(String, String), String> {
    for line in output.lines() {
        let line = line.trim_end_matches('\r');
        if let Some(message) = line.strip_prefix("ERR\t") {
            return Err(message.trim().to_string());
        }
        let parts: Vec<&str> = line.split('\t').collect();
        if parts.first().copied() == Some("SET") && parts.len() >= 3 {
            return Ok((parts[1].trim().to_string(), parts[2].trim().to_string()));
        }
    }
    Err("PowerShell 未返回无线电状态".to_string())
}

fn set_radio(kind: &str, label: &str, on: bool) -> Result<(), String> {
    let action = if on { "on" } else { "off" };
    let script = RADIO_SCRIPT
        .replace("__KIND__", kind)
        .replace("__ACTION__", action);
    let output = run_powershell(&script).map_err(|e| format!("设置 {label} 失败：{e}"))?;
    let (status, now) =
        parse_set_result(&output).map_err(|e| format!("设置 {label} 失败：{e}"))?;
    if status != "Allowed" {
        let hint = match status.as_str() {
            "DeniedByUser" => "用户或系统策略拒绝了无线电控制请求，请确认未受组策略限制",
            "DeniedBySystem" => "系统拒绝了无线电控制请求，请确认本程序以管理员身份运行且无线电服务正常",
            _ => "请检查飞行模式、无线电管理服务以及设备管理器中的网卡/蓝牙设备状态",
        };
        return Err(format!(
            "设置 {label} 失败：RadioAccessStatus={status}，{hint}"
        ));
    }
    let expected = if on { "On" } else { "Off" };
    invalidate_radio_cache();
    if now != expected {
        return Err(format!(
            "设置 {label} 失败：指令已发送但无线电状态仍为 {now}（期望 {expected}）"
        ));
    }
    Ok(())
}

/// Turn the WiFi radio on/off through the Windows Radio API.
/// Verified on this machine: off -> on restores WLAN "Up" within ~1-2 s.
pub fn set_wifi(on: bool) -> Result<(), String> {
    set_radio("WiFi", "WiFi", on)
}

/// Turn the Bluetooth radio on/off through the Windows Radio API.
pub fn set_bluetooth(on: bool) -> Result<(), String> {
    set_radio("Bluetooth", "蓝牙", on)
}

// ---------------------------------------------------------------------------
// 2) Sleep (S3) — powrprof!SetSuspendState
// ---------------------------------------------------------------------------

/// Enter S3 sleep immediately (hibernate = false, force = false, disable wake events = false).
/// Uses powrprof!SetSuspendState via the windows crate. Compile-verified only; not invoked in tests
/// because it would suspend the session.
pub fn sleep_now() -> Result<(), String> {
    let ok = unsafe { SetSuspendState(0, 0, 0) };
    if ok != 0 {
        Ok(())
    } else {
        let err = unsafe { GetLastError() };
        Err(format!(
            "进入睡眠失败（SetSuspendState 错误码 {}），请确认系统支持 S3 睡眠且未被电源策略禁用",
            err.0
        ))
    }
}

// ---------------------------------------------------------------------------
// 3) Adaptive brightness + AC/DC display brightness (active power scheme)
// ---------------------------------------------------------------------------

const GUID_SUB_VIDEO: GUID = GUID::from_values(
    0x7516_b95f,
    0xf776,
    0x4464,
    [0x8c, 0x53, 0x06, 0x16, 0x7f, 0x40, 0xcc, 0x99],
);
const GUID_VIDEO_BRIGHTNESS: GUID = GUID::from_values(
    0xaded_5e82,
    0xb909,
    0x4619,
    [0x99, 0x49, 0xf5, 0xd7, 0x1d, 0xac, 0x0b, 0xcb],
);
const GUID_ADAPTIVE_BRIGHTNESS: GUID = GUID::from_values(
    0xfbd9_aa66,
    0x9553,
    0x4097,
    [0xba, 0x44, 0xed, 0x6e, 0x9d, 0x65, 0xea, 0xb8],
);

fn active_scheme_guid() -> Result<GUID, String> {
    unsafe {
        let mut ptr: *mut GUID = std::ptr::null_mut();
        let rc = PowerGetActiveScheme(None, &mut ptr);
        if rc.0 != 0 || ptr.is_null() {
            return Err(format!(
                "无法读取当前电源方案（PowerGetActiveScheme 错误码 {}）",
                rc.0
            ));
        }
        let guid = *ptr;
        let _ = LocalFree(Some(HLOCAL(ptr.cast::<c_void>())));
        Ok(guid)
    }
}

fn read_setting_both(sub: &GUID, setting: &GUID) -> Option<(u32, u32)> {
    let scheme = active_scheme_guid().ok()?;
    unsafe {
        let mut ac: u32 = 0;
        let mut dc: u32 = 0;
        let rc_ac = PowerReadACValueIndex(
            None,
            Some(&scheme as *const GUID),
            Some(sub as *const GUID),
            Some(setting as *const GUID),
            &mut ac,
        );
        if rc_ac.0 != 0 {
            return None;
        }
        let rc_dc = PowerReadDCValueIndex(
            None,
            Some(&scheme as *const GUID),
            Some(sub as *const GUID),
            Some(setting as *const GUID),
            &mut dc,
        );
        if rc_dc != 0 {
            return None;
        }
        Some((ac, dc))
    }
}

fn write_setting_both(
    sub: &GUID,
    setting: &GUID,
    ac: u32,
    dc: u32,
    label: &str,
) -> Result<(), String> {
    let scheme = active_scheme_guid()?;
    unsafe {
        let rc_ac = PowerWriteACValueIndex(
            None,
            &scheme,
            Some(sub as *const GUID),
            Some(setting as *const GUID),
            ac,
        );
        if rc_ac.0 != 0 {
            return Err(format!(
                "设置{label}失败（PowerWriteACValueIndex 错误码 {}），请尝试以管理员身份运行",
                rc_ac.0
            ));
        }
        let rc_dc = PowerWriteDCValueIndex(
            None,
            &scheme,
            Some(sub as *const GUID),
            Some(setting as *const GUID),
            dc,
        );
        if rc_dc != 0 {
            return Err(format!(
                "设置{label}失败（PowerWriteDCValueIndex 错误码 {rc_dc}），请尝试以管理员身份运行"
            ));
        }
        let rc_activate = PowerSetActiveScheme(None, Some(&scheme as *const GUID));
        if rc_activate.0 != 0 {
            return Err(format!(
                "设置{label}失败（PowerSetActiveScheme 错误码 {}），新设置可能未生效",
                rc_activate.0
            ));
        }
    }
    let now = read_setting_both(sub, setting)
        .ok_or_else(|| format!("设置{label}后无法回读校验（可能权限不足）"))?;
    if now != (ac, dc) {
        return Err(format!(
            "设置{label}后校验失败：当前交流={} / 直流={}（期望 {} / {}）",
            now.0, now.1, ac, dc
        ));
    }
    Ok(())
}

/// Read Windows adaptive brightness (SUB_VIDEO / ADAPTBRIGHT).
/// Returns `Some(true)` if enabled on either AC or DC (the setter always writes both).
pub fn adaptive_brightness() -> Option<bool> {
    let (ac, dc) = read_setting_both(&GUID_SUB_VIDEO, &GUID_ADAPTIVE_BRIGHTNESS)?;
    Some(ac != 0 || dc != 0)
}

/// Enable/disable Windows adaptive brightness for both AC and DC on the active power scheme.
pub fn set_adaptive_brightness(on: bool) -> Result<(), String> {
    let value = if on { 1 } else { 0 };
    write_setting_both(
        &GUID_SUB_VIDEO,
        &GUID_ADAPTIVE_BRIGHTNESS,
        value,
        value,
        "自适应亮度",
    )
}

/// Read Windows display brightness percentages (SUB_VIDEO / VIDEONORMALLEVEL) as (AC%, DC%).
pub fn brightness_ac_dc() -> Option<(u8, u8)> {
    let (ac, dc) = read_setting_both(&GUID_SUB_VIDEO, &GUID_VIDEO_BRIGHTNESS)?;
    Some((ac.min(100) as u8, dc.min(100) as u8))
}

/// Set Windows display brightness percentages for AC and DC on the active power scheme (0-100).
pub fn set_brightness_ac_dc(ac_pct: u8, dc_pct: u8) -> Result<(), String> {
    if ac_pct > 100 || dc_pct > 100 {
        return Err("屏幕亮度百分比必须在 0–100 之间".to_string());
    }
    write_setting_both(
        &GUID_SUB_VIDEO,
        &GUID_VIDEO_BRIGHTNESS,
        ac_pct as u32,
        dc_pct as u32,
        "屏幕亮度",
    )
}

// ---------------------------------------------------------------------------
// 4) Lock workstation — user32!LockWorkStation (dynamic, no extra feature)
// ---------------------------------------------------------------------------

type LockWorkstationFn = unsafe extern "system" fn() -> i32;

unsafe fn resolve_proc<T: Copy>(module: HMODULE, name: PCSTR) -> Option<T> {
    let proc = GetProcAddress(module, name)?;
    Some(std::mem::transmute_copy::<unsafe extern "system" fn() -> isize, T>(&proc))
}

/// Lock the current workstation (Win+L equivalent) via user32!LockWorkStation.
/// Compile-verified only; not invoked in tests because it would interrupt the session.
pub fn lock_workstation() -> Result<(), String> {
    unsafe {
        let module = LoadLibraryW(w!("user32.dll"))
            .map_err(|e| format!("无法加载 user32.dll：{e}"))?;
        let result = match resolve_proc::<LockWorkstationFn>(module, s!("LockWorkStation")) {
            Some(func) => {
                if func() != 0 {
                    Ok(())
                } else {
                    Err(format!(
                        "锁定工作站失败（Windows 错误码 {}），请确认当前会话允许锁定",
                        GetLastError().0
                    ))
                }
            }
            None => Err("user32.dll 中未找到 LockWorkStation 函数".to_string()),
        };
        let _ = FreeLibrary(module);
        result
    }
}
