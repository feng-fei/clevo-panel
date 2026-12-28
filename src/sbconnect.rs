#![allow(dead_code)]
//! Sound Blaster Connect (Creative UWP app) integration for Clevo Control Center.
//!
//! What was verified on this machine (Clevo T1000 / Realtek + Creative SB Connect 2.2.15.0):
//! - The UWP package `CreativeTechnologyLtd.SoundBlasterConnect_2.2.15.0_x86__13fcda18mhdz2`
//!   provides the real Sound Blaster effects (SBX / BlasterX Acoustic Engine, Crystalizer,
//!   Surround, Dialog+, Smart Volume, Scout Mode, EAX, profiles). Audio processing is done by
//!   Creative's APO (MBAPO264.dll attached to the Realtek endpoint), not by Windows volume.
//! - The active effect/profile state is stored as Creative FX properties on the default render
//!   endpoint:
//!   `HKLM\SOFTWARE\Microsoft\Windows\CurrentVersion\MMDevices\Audio\Render\<endpoint>\FxProperties`
//!   The SBX master switch is the property `{3C14ECCC-4A1F-47F7-91DD-BF45AF920A4D},0`
//!   (MasterOnOffFeatureId) as a 12-byte VT_BOOL blob (bytes 8..12 = 0/1). Verified by toggling
//!   the master switch in the official app and diffing the registry: this value and the
//!   dependent effect keys flip together and survive closing the app.
//! - The official app is a UWP XAML app ("Sound Blaster Connect", AppId "App") that can be
//!   driven safely through UI Automation: launch via `explorer.exe shell:AppsFolder\<AUMID>`;
//!   on the dashboard page the master switch is a TogglePattern button named
//!   "BlasterX Acoustic Engine" (language independent), and the profile list items expose
//!   SelectionItemPattern with a child Text AutomationId "txtblkName" (localized name).
//!   Toggling via UI Automation updates the Creative FX properties immediately. This module
//!   uses that verified path for set_enabled()/set_profile() and never writes APO registry
//!   properties directly.
//! - The Creative.UWPRPCService (service "UWPService", ncalrpc endpoint
//!   "HsaSampleRpcEndpoint", RPC interface 99fd6f77-7512-4b72-889e-6204c146ed57 v1.0, NDR32)
//!   exposes RemoteOpen/RemoteClose, endpoint lookup, EPPropstoreGet/Set (17/18) and
//!   FXPropstoreGet/Set (19/20). A raw client can read FX properties (verified:
//!   FXPropstoreGet returned the same bool/float/uint32 values as the registry), but the
//!   protocol uses a MIDL context handle plus a blocking callback/listener RPC (proc 2) that
//!   registers a callback object on the server. Calling RemoteClose/rundown without that
//!   listener crashes Creative.UWPRPCService (observed 0xc0000005 at +0x13c02), so this
//!   module deliberately does not call the RPC service directly. All control goes through the
//!   vendor app; all read-only state comes from the FX property registry or the app UI tree.
//! - If Sound Blaster Connect is not installed or the app/service cannot be driven, every
//!   write API returns a clear Chinese error; probe()/refresh() remain read-only.

use std::ffi::c_void;
use std::io::Read;
use std::os::windows::process::CommandExt;
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Mutex;
use std::time::{Duration, Instant};

use windows::core::{BSTR, GUID, PCWSTR};
use windows::Win32::Foundation::PROPERTYKEY;
use windows::Win32::Media::Audio::{eConsole, eRender, IMMDeviceEnumerator, MMDeviceEnumerator};
use windows::Win32::System::Com::{
    CoCreateInstance, CoInitializeEx, CoTaskMemFree, CoUninitialize, CLSCTX_ALL,
    COINIT_MULTITHREADED, STGM_READ,
};
use windows::Win32::System::Registry::{
    RegCloseKey, RegOpenKeyExW, RegQueryValueExW, HKEY, HKEY_LOCAL_MACHINE, KEY_READ, REG_BINARY,
    REG_DWORD, REG_VALUE_TYPE,
};
use windows::Win32::UI::Shell::PropertiesSystem::IPropertyStore;

const CREATE_NO_WINDOW: u32 = 0x0800_0000;
const PS_TIMEOUT: Duration = Duration::from_secs(20);
const PROC_CACHE_TTL: Duration = Duration::from_millis(1200);
const PROFILE_QUERY_INTERVAL: Duration = Duration::from_millis(5000);

const PACKAGE_FAMILY: &str = "CreativeTechnologyLtd.SoundBlasterConnect_13fcda18mhdz2";
const APP_AUMID: &str = "CreativeTechnologyLtd.SoundBlasterConnect_13fcda18mhdz2!App";
const APP_PROCESS: &str = "Creative.SBConnect.exe";
const SERVICE_PROCESS: &str = "Creative.UWPRPCService.exe";
const APP_WINDOW_NAME: &str = "Sound Blaster Connect";
const MASTER_TOGGLE_NAME: &str = "BlasterX Acoustic Engine";

/// MasterOnOffFeatureId PKEY = {3C14ECCC-4A1F-47F7-91DD-BF45AF920A4D}, 0
const MASTER_FEATURE_KEY: &str = "{3c14eccc-4a1f-47f7-91dd-bf45af920a4d},0";
/// CrystalizerFeatureId PKEY (changes together with the master switch; informational only)
const CRYSTALIZER_FEATURE_KEY: &str = "{3cd83c04-868f-4f08-8d75-b4625ffe3b31},0";

/// PKEY_Device_FriendlyName = {a45c254e-df1c-4efd-8020-67d146a850e0}, pid 14.
const PKEY_DEVICE_FRIENDLY_NAME: PROPERTYKEY = PROPERTYKEY {
    fmtid: GUID::from_u128(0xa45c254e_df1c_4efd_8020_67d146a850e0),
    pid: 14,
};

const FALLBACK_DEFAULT_NAME: &str = "默认播放设备";

const STATIC_PROFILES: &[&str] = &[
    "Gaming",
    "Cinema",
    "Concert",
    "Night",
    "Neutral",
    "ArenaOfValor",
    "Battlefield1",
    "CallOfDuty",
    "CounterStrike",
    "Dota2",
    "FPS",
    "Overwatch",
    "PlayerUnknown",
    "Racing",
    "RPG",
];

#[derive(Debug, Clone, Default, PartialEq)]
pub struct SbConnectInfo {
    pub installed: bool,
    pub app_running: bool,
    pub service_running: bool,
    pub enabled: Option<bool>,
    pub profile: Option<String>,
    pub profiles: Vec<String>,
    pub active_device: Option<String>,
    pub notes: Vec<String>,
}

// ---------------------------------------------------------------------------
// Hidden PowerShell helper
// ---------------------------------------------------------------------------

struct CmdResult {
    exit_code: Option<i32>,
    stdout: Vec<u8>,
    stderr: Vec<u8>,
}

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

fn base64_decode(text: &str) -> Option<Vec<u8>> {
    let mut values = Vec::with_capacity(text.len());
    for b in text.bytes() {
        let v = match b {
            b'A'..=b'Z' => b - b'A',
            b'a'..=b'z' => b - b'a' + 26,
            b'0'..=b'9' => b - b'0' + 52,
            b'+' => 62,
            b'/' => 63,
            b'=' => 64,
            b'\r' | b'\n' | b' ' | b'\t' => continue,
            _ => return None,
        };
        values.push(v);
    }
    let mut out = Vec::with_capacity(values.len() / 4 * 3);
    let mut i = 0usize;
    while i + 4 <= values.len() {
        let a = values[i];
        let b = values[i + 1];
        let c = values[i + 2];
        let d = values[i + 3];
        if a == 64 || b == 64 {
            return None;
        }
        out.push((a << 2) | (b >> 4));
        if c != 64 {
            out.push((b << 4) | (c >> 2));
            if d != 64 {
                out.push((c << 6) | d);
            }
        }
        i += 4;
    }
    Some(out)
}

fn b64_utf8(text: &str) -> String {
    base64_encode(text.as_bytes())
}

fn encode_powershell(script: &str) -> String {
    let mut utf16 = Vec::with_capacity(script.len() * 2 + 2);
    for unit in script.encode_utf16() {
        utf16.extend_from_slice(&unit.to_le_bytes());
    }
    base64_encode(&utf16)
}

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
        let stderr = String::from_utf8_lossy(&result.stderr).trim().to_string();
        let detail = if !stderr.is_empty() {
            stderr
        } else {
            stdout.trim().to_string()
        };
        return Err(if detail.is_empty() {
            format!("PowerShell 执行失败（退出码 {}）", result.exit_code.unwrap_or(-1))
        } else {
            format!("PowerShell 执行失败：{detail}")
        });
    }
    Ok(stdout)
}

// ---------------------------------------------------------------------------
// Process / package probing
// ---------------------------------------------------------------------------

fn tasklist_has(image: &str) -> bool {
    let args = vec![
        "/FI".to_string(),
        format!("IMAGENAME eq {image}"),
        "/NH".to_string(),
    ];
    match run_hidden("tasklist", &args, Duration::from_secs(6)) {
        Ok(result) => {
            let text = String::from_utf8_lossy(&result.stdout).to_ascii_lowercase();
            text.contains(&image.to_ascii_lowercase())
        }
        Err(_) => false,
    }
}

struct ProcCache {
    at: Instant,
    app: bool,
    service: bool,
}

static PROC_CACHE: Mutex<Option<ProcCache>> = Mutex::new(None);

fn invalidate_proc_cache() {
    if let Ok(mut guard) = PROC_CACHE.lock() {
        *guard = None;
    }
}

fn processes_cached() -> (bool, bool) {
    if let Ok(guard) = PROC_CACHE.lock() {
        if let Some(cache) = guard.as_ref() {
            if cache.at.elapsed() < PROC_CACHE_TTL {
                return (cache.app, cache.service);
            }
        }
    }
    let app = tasklist_has(APP_PROCESS);
    let service = tasklist_has(SERVICE_PROCESS);
    if let Ok(mut guard) = PROC_CACHE.lock() {
        *guard = Some(ProcCache {
            at: Instant::now(),
            app,
            service,
        });
    }
    (app, service)
}

fn to_wide(text: &str) -> Vec<u16> {
    text.encode_utf16().chain(std::iter::once(0)).collect()
}

fn package_installed() -> bool {
    let sub = "SOFTWARE\\Microsoft\\Windows\\CurrentVersion\\AppModel\\StateRepository\\Cache\\PackageFamily\\Index\\PackageFamilyName\\CreativeTechnologyLtd.SoundBlasterConnect_13fcda18mhdz2";
    let wide = to_wide(sub);
    let mut key = HKEY::default();
    let status = unsafe {
        RegOpenKeyExW(
            HKEY_LOCAL_MACHINE,
            PCWSTR(wide.as_ptr()),
            Some(0),
            KEY_READ,
            &mut key,
        )
    };
    if status.0 == 0 {
        let _ = unsafe { RegCloseKey(key) };
        true
    } else {
        false
    }
}

fn read_fx_bool(fx_key_path: &str, value_name: &str) -> Option<bool> {
    let wide_path = to_wide(fx_key_path);
    let mut key = HKEY::default();
    let status = unsafe {
        RegOpenKeyExW(
            HKEY_LOCAL_MACHINE,
            PCWSTR(wide_path.as_ptr()),
            Some(0),
            KEY_READ,
            &mut key,
        )
    };
    if status.0 != 0 {
        return None;
    }
    let wide_value = to_wide(value_name);
    let mut buf = [0u8; 64];
    let mut size = buf.len() as u32;
    let mut ty = REG_VALUE_TYPE(0);
    let status = unsafe {
        RegQueryValueExW(
            key,
            PCWSTR(wide_value.as_ptr()),
            None,
            Some(&mut ty),
            Some(buf.as_mut_ptr()),
            Some(&mut size),
        )
    };
    let _ = unsafe { RegCloseKey(key) };
    if status.0 != 0 {
        return None;
    }
    let len = (size as usize).min(buf.len());
    if ty == REG_BINARY {
        if len >= 12 {
            // PROPVARIANT-like blob stored by Creative: 4-byte type, 4-byte reserved, 4-byte value.
            let value = u32::from_le_bytes([buf[8], buf[9], buf[10], buf[11]]);
            return Some(value != 0);
        }
        return None;
    }
    if ty == REG_DWORD {
        if len >= 4 {
            let value = u32::from_le_bytes([buf[0], buf[1], buf[2], buf[3]]);
            return Some(value != 0);
        }
    }
    None
}

// ---------------------------------------------------------------------------
// Minimal Core Audio read (default render endpoint name + id)
// ---------------------------------------------------------------------------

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

unsafe fn default_endpoint_id_and_name() -> Option<(String, Option<String>)> {
    let enumerator: IMMDeviceEnumerator =
        CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL).ok()?;
    let device = enumerator.GetDefaultAudioEndpoint(eRender, eConsole).ok()?;
    let raw_id = device.GetId().ok()?;
    if raw_id.is_null() {
        return None;
    }
    let id = raw_id.to_string().ok();
    CoTaskMemFree(Some(raw_id.0 as *const c_void));
    let id = id?.trim().to_string();
    if id.is_empty() {
        return None;
    }
    let name = (|| -> Option<String> {
        let store: IPropertyStore = device.OpenPropertyStore(STGM_READ).ok()?;
        let value = store.GetValue(&PKEY_DEVICE_FRIENDLY_NAME).ok()?;
        let bstr = BSTR::try_from(&value).ok()?;
        let name = String::try_from(&bstr).ok()?;
        let name = name.trim().to_string();
        (!name.is_empty()).then_some(name)
    })();
    Some((id, name))
}

fn endpoint_reg_guid(id: &str) -> Option<String> {
    let end = id.rfind('}')?;
    let start = id[..=end].rfind('{')?;
    Some(id[start..=end].to_string())
}

struct AudioEndpointProbe {
    id: Option<String>,
    name: Option<String>,
}

fn probe_default_endpoint() -> AudioEndpointProbe {
    let _com = ComGuard::init();
    match unsafe { default_endpoint_id_and_name() } {
        Some((id, name)) => AudioEndpointProbe {
            id: Some(id),
            name,
        },
        None => AudioEndpointProbe {
            id: None,
            name: None,
        },
    }
}

fn fx_properties_path(endpoint_guid: &str) -> String {
    format!(
        "SOFTWARE\\Microsoft\\Windows\\CurrentVersion\\MMDevices\\Audio\\Render\\{endpoint_guid}\\FxProperties"
    )
}

fn read_enabled_for_endpoint(endpoint_id: Option<&str>) -> Option<bool> {
    let id = endpoint_id?;
    let guid = endpoint_reg_guid(id)?;
    let path = fx_properties_path(&guid);
    read_fx_bool(&path, MASTER_FEATURE_KEY)
}

// ---------------------------------------------------------------------------
// LocalState profiles (IDs + localized display names)
// ---------------------------------------------------------------------------

fn local_state_profiles_dir() -> Option<std::path::PathBuf> {
    let local = std::env::var_os("LOCALAPPDATA")?;
    let base = std::path::PathBuf::from(local)
        .join("Packages")
        .join(PACKAGE_FAMILY)
        .join("LocalState");
    for variant in ["Creative.SBConnect.SBX360", "Creative.SBConnect.SBX720"] {
        let dir = base.join(variant).join("Profiles");
        if dir.is_dir() {
            return Some(dir);
        }
    }
    None
}

fn profile_ids() -> Vec<String> {
    if let Some(dir) = local_state_profiles_dir() {
        if let Ok(entries) = std::fs::read_dir(dir) {
            let mut ids: Vec<String> = entries
                .filter_map(|entry| entry.ok())
                .filter_map(|entry| {
                    let path = entry.path();
                    if path.extension().and_then(|e| e.to_str()).map(|e| e.eq_ignore_ascii_case("json")) == Some(true) {
                        path.file_stem().and_then(|s| s.to_str()).map(|s| s.to_string())
                    } else {
                        None
                    }
                })
                .collect();
            ids.sort();
            if !ids.is_empty() {
                return ids;
            }
        }
    }
    STATIC_PROFILES.iter().map(|s| s.to_string()).collect()
}

fn json_string_field(text: &str, field: &str) -> Option<String> {
    let pattern = format!("\"{field}\":\"");
    let start = text.find(&pattern)? + pattern.len();
    let rest = &text[start..];
    let mut out = String::new();
    let mut chars = rest.chars();
    while let Some(c) = chars.next() {
        match c {
            '"' => return Some(out),
            '\\' => match chars.next()? {
                'n' => out.push('\n'),
                'r' => out.push('\r'),
                't' => out.push('\t'),
                'u' => {
                    let hex: String = chars.by_ref().take(4).collect();
                    if let Ok(v) = u32::from_str_radix(&hex, 16) {
                        if let Some(ch) = char::from_u32(v) {
                            out.push(ch);
                        }
                    }
                }
                other => out.push(other),
            },
            other => out.push(other),
        }
    }
    None
}

fn localized_profile_name(profile_id: &str) -> Option<String> {
    let dir = local_state_profiles_dir()?;
    let path = dir.join(format!("{profile_id}.json"));
    let raw = std::fs::read(&path).ok()?;
    let text = String::from_utf8_lossy(&raw);
    let text = text.trim_start_matches('\u{feff}');
    json_string_field(text, "Name").filter(|s| !s.trim().is_empty())
}

fn canonical_profile_id(input: &str) -> Option<String> {
    let raw = input.trim();
    if raw.is_empty() {
        return None;
    }
    let norm: String = raw
        .chars()
        .flat_map(|c| c.to_lowercase())
        .filter(|c| !c.is_whitespace() && *c != '_' && *c != '-')
        .collect();
    let ids = profile_ids();
    for id in &ids {
        if id.to_lowercase() == norm {
            return Some(id.clone());
        }
    }
    for id in &ids {
        if let Some(name) = localized_profile_name(id) {
            let local_norm: String = name
                .chars()
                .flat_map(|c| c.to_lowercase())
                .filter(|c| !c.is_whitespace() && *c != '_' && *c != '-')
                .collect();
            if local_norm == norm {
                return Some(id.clone());
            }
        }
    }
    let alias = match norm.as_str() {
        "game" | "gaming" | "游戏" => "Gaming",
        "movie" | "theater" | "theatre" | "cinema" | "影片" | "影院" => "Cinema",
        "music" | "concert" | "音乐" => "Concert",
        "night" | "夜间" => "Night",
        "direct" | "neutral" | "flat" | "off" | "直通" | "中性" => "Neutral",
        "arenaofvalor" => "ArenaOfValor",
        "battlefield" | "battlefield1" => "Battlefield1",
        "callofduty" => "CallOfDuty",
        "counterstrike" => "CounterStrike",
        "dota2" => "Dota2",
        "fps" => "FPS",
        "overwatch" => "Overwatch",
        "playerunknown" => "PlayerUnknown",
        "racing" => "Racing",
        "rpg" => "RPG",
        _ => return None,
    };
    if ids.iter().any(|id| id == alias) {
        Some(alias.to_string())
    } else {
        Some(alias.to_string())
    }
}

// ---------------------------------------------------------------------------
// UI Automation PowerShell scripts (ASCII-only; dynamic data passed as base64)
// ---------------------------------------------------------------------------

const PS_READ_STATE: &str = r#"
Add-Type -AssemblyName UIAutomationClient
Add-Type -AssemblyName UIAutomationTypes
$ErrorActionPreference = 'Stop'
$root = [System.Windows.Automation.AutomationElement]::RootElement
$cond = New-Object System.Windows.Automation.PropertyCondition([System.Windows.Automation.AutomationElement]::NameProperty, 'Sound Blaster Connect')
$win = $root.FindFirst([System.Windows.Automation.TreeScope]::Children, $cond)
if ($win -eq $null) { Write-Output 'NOWIN'; exit 0 }
Write-Output ('HWND=' + $win.Current.NativeWindowHandle)
$menuCond = New-Object System.Windows.Automation.PropertyCondition([System.Windows.Automation.AutomationElement]::AutomationIdProperty, 'MenuItemListbox')
$menu = $win.FindFirst([System.Windows.Automation.TreeScope]::Descendants, $menuCond)
if ($menu -ne $null) { Write-Output 'MENU=1' } else { Write-Output 'MENU=0' }
$all = $win.FindAll([System.Windows.Automation.TreeScope]::Descendants, [System.Windows.Automation.Condition]::TrueCondition)
$walker = [System.Windows.Automation.TreeWalker]::ControlViewWalker
$prof = $null
foreach ($e in $all) {
  if ($e.Current.AutomationId -eq 'txtblkName') {
    $p = $walker.GetParent($e)
    while ($p -ne $null -and $p.Current.ControlType.ProgrammaticName -ne 'ControlType.ListItem') { $p = $walker.GetParent($p) }
    if ($p -ne $null) {
      try { $sp = $p.GetCurrentPattern([System.Windows.Automation.SelectionItemPattern]::Pattern); if ($sp.Current.IsSelected) { $prof = $e.Current.Name; break } } catch {}
    }
  }
}
if ($prof -ne $null) { Write-Output ('PROFILE64=' + [Convert]::ToBase64String([Text.Encoding]::UTF8.GetBytes($prof))) } else { Write-Output 'PROFILE64=' }
$master = ''
foreach ($e in $all) {
  if ($e.Current.Name -eq 'BlasterX Acoustic Engine') {
    try { $tp = $e.GetCurrentPattern([System.Windows.Automation.TogglePattern]::Pattern); $master = [string]$tp.Current.ToggleState; break } catch {}
  }
}
Write-Output ('MASTER=' + $master)
"#;

const PS_SET_ENABLED: &str = r#"
$ErrorActionPreference = 'Stop'
Add-Type -AssemblyName UIAutomationClient
Add-Type -AssemblyName UIAutomationTypes
$target = [Text.Encoding]::UTF8.GetString([Convert]::FromBase64String('__TARGET_B64__'))
$root = [System.Windows.Automation.AutomationElement]::RootElement
$cond = New-Object System.Windows.Automation.PropertyCondition([System.Windows.Automation.AutomationElement]::NameProperty, 'Sound Blaster Connect')
$win = $root.FindFirst([System.Windows.Automation.TreeScope]::Children, $cond)
if ($win -eq $null) { Write-Output 'ERR window not found'; exit 0 }
Write-Output ('HWND=' + $win.Current.NativeWindowHandle)
$menuCond = New-Object System.Windows.Automation.PropertyCondition([System.Windows.Automation.AutomationElement]::AutomationIdProperty, 'MenuItemListbox')
$menu = $win.FindFirst([System.Windows.Automation.TreeScope]::Descendants, $menuCond)
if ($menu -ne $null) {
  $liCond = New-Object System.Windows.Automation.PropertyCondition([System.Windows.Automation.AutomationElement]::ControlTypeProperty, [System.Windows.Automation.ControlType]::ListItem)
  $items = $menu.FindAll([System.Windows.Automation.TreeScope]::Children, $liCond)
  if ($items.Count -gt 0) {
    try {
      $sp0 = $items[0].GetCurrentPattern([System.Windows.Automation.SelectionItemPattern]::Pattern)
      if (-not $sp0.Current.IsSelected) { $sp0.Select(); Start-Sleep -Milliseconds 1000 }
    } catch {}
  }
}
$found = $false
for ($i = 0; $i -lt 20; $i++) {
  $all = $win.FindAll([System.Windows.Automation.TreeScope]::Descendants, [System.Windows.Automation.Condition]::TrueCondition)
  $btn = $null
  foreach ($e in $all) { if ($e.Current.Name -eq 'BlasterX Acoustic Engine') { $btn = $e; break } }
  if ($btn -ne $null) {
    $found = $true
    try {
      $tp = $btn.GetCurrentPattern([System.Windows.Automation.TogglePattern]::Pattern)
      $cur = [string]$tp.Current.ToggleState
      Write-Output ('BEFORE=' + $cur)
      if ($cur -eq $target) { Write-Output 'OK already'; exit 0 }
      $tp.Toggle()
      Start-Sleep -Milliseconds 700
      Write-Output 'OK toggled'
      exit 0
    } catch { Write-Output ('ERR toggle failed: ' + $_.Exception.Message); exit 0 }
  }
  Start-Sleep -Milliseconds 300
}
if (-not $found) { Write-Output 'ERR master switch not found' }
"#;

const PS_SET_PROFILE: &str = r#"
$ErrorActionPreference = 'Stop'
Add-Type -AssemblyName UIAutomationClient
Add-Type -AssemblyName UIAutomationTypes
$name = [Text.Encoding]::UTF8.GetString([Convert]::FromBase64String('__NAME_B64__'))
$id = [Text.Encoding]::UTF8.GetString([Convert]::FromBase64String('__ID_B64__'))
$root = [System.Windows.Automation.AutomationElement]::RootElement
$cond = New-Object System.Windows.Automation.PropertyCondition([System.Windows.Automation.AutomationElement]::NameProperty, 'Sound Blaster Connect')
$win = $root.FindFirst([System.Windows.Automation.TreeScope]::Children, $cond)
if ($win -eq $null) { Write-Output 'ERR window not found'; exit 0 }
Write-Output ('HWND=' + $win.Current.NativeWindowHandle)
$menuCond = New-Object System.Windows.Automation.PropertyCondition([System.Windows.Automation.AutomationElement]::AutomationIdProperty, 'MenuItemListbox')
$menu = $win.FindFirst([System.Windows.Automation.TreeScope]::Descendants, $menuCond)
if ($menu -ne $null) {
  $liCond = New-Object System.Windows.Automation.PropertyCondition([System.Windows.Automation.AutomationElement]::ControlTypeProperty, [System.Windows.Automation.ControlType]::ListItem)
  $items = $menu.FindAll([System.Windows.Automation.TreeScope]::Children, $liCond)
  if ($items.Count -gt 0) {
    try {
      $sp0 = $items[0].GetCurrentPattern([System.Windows.Automation.SelectionItemPattern]::Pattern)
      if (-not $sp0.Current.IsSelected) { $sp0.Select(); Start-Sleep -Milliseconds 1000 }
    } catch {}
  }
}
$walker = [System.Windows.Automation.TreeWalker]::ControlViewWalker
for ($i = 0; $i -lt 15; $i++) {
  $all = $win.FindAll([System.Windows.Automation.TreeScope]::Descendants, [System.Windows.Automation.Condition]::TrueCondition)
  foreach ($e in $all) {
    if ($e.Current.AutomationId -eq 'txtblkName' -and ($e.Current.Name -eq $name -or $e.Current.Name -eq $id)) {
      $p = $walker.GetParent($e)
      while ($p -ne $null -and $p.Current.ControlType.ProgrammaticName -ne 'ControlType.ListItem') { $p = $walker.GetParent($p) }
      if ($p -ne $null) {
        try {
          $sp = $p.GetCurrentPattern([System.Windows.Automation.SelectionItemPattern]::Pattern)
          if ($sp.Current.IsSelected) { Write-Output 'OK already'; exit 0 }
          $sp.Select()
          Start-Sleep -Milliseconds 1000
          $ok = $false
          foreach ($e2 in $win.FindAll([System.Windows.Automation.TreeScope]::Descendants, [System.Windows.Automation.Condition]::TrueCondition)) {
            if ($e2.Current.AutomationId -eq 'txtblkName' -and ($e2.Current.Name -eq $name -or $e2.Current.Name -eq $id)) {
              $p2 = $walker.GetParent($e2)
              while ($p2 -ne $null -and $p2.Current.ControlType.ProgrammaticName -ne 'ControlType.ListItem') { $p2 = $walker.GetParent($p2) }
              if ($p2 -ne $null) { try { $sp2 = $p2.GetCurrentPattern([System.Windows.Automation.SelectionItemPattern]::Pattern); if ($sp2.Current.IsSelected) { $ok = $true } } catch {} }
              break
            }
          }
          if ($ok) { Write-Output 'OK selected' } else { Write-Output 'WARN selected-unverified' }
          exit 0
        } catch { Write-Output ('ERR select failed: ' + $_.Exception.Message); exit 1 }
      }
    }
  }
  Start-Sleep -Milliseconds 300
}
Write-Output 'ERR profile item not found'
"#;

const PS_CLOSE_APP: &str = r#"
$ErrorActionPreference = 'SilentlyContinue'
Add-Type -AssemblyName UIAutomationClient
Add-Type -AssemblyName UIAutomationTypes
$root = [System.Windows.Automation.AutomationElement]::RootElement
$cond = New-Object System.Windows.Automation.PropertyCondition([System.Windows.Automation.AutomationElement]::NameProperty, 'Sound Blaster Connect')
$win = $root.FindFirst([System.Windows.Automation.TreeScope]::Children, $cond)
if ($win -eq $null) { Write-Output 'NOWIN'; exit 0 }
$c2 = New-Object System.Windows.Automation.PropertyCondition([System.Windows.Automation.AutomationElement]::AutomationIdProperty, 'Close')
$btn = $win.FindFirst([System.Windows.Automation.TreeScope]::Descendants, $c2)
if ($btn -ne $null) {
  try { $ip = $btn.GetCurrentPattern([System.Windows.Automation.InvokePattern]::Pattern); $ip.Invoke(); Write-Output 'CLOSED' } catch { Write-Output 'ERR close' }
} else {
  try { $wp = $win.GetCurrentPattern([System.Windows.Automation.WindowPattern]::Pattern); $wp.Close(); Write-Output 'CLOSEDW' } catch { Write-Output 'ERR no close button' }
}
"#;

struct UiState {
    window: bool,
    menu_ready: bool,
    profile_display: Option<String>,
    master: Option<bool>,
}

fn parse_ui_state(output: &str) -> UiState {
    let mut state = UiState {
        window: false,
        menu_ready: false,
        profile_display: None,
        master: None,
    };
    for line in output.lines() {
        let line = line.trim().trim_end_matches('\r');
        if line == "NOWIN" {
            return state;
        }
        if let Some(v) = line.strip_prefix("HWND=") {
            if !v.is_empty() && v != "0" {
                state.window = true;
            }
        } else if line == "MENU=1" {
            state.menu_ready = true;
        } else if let Some(v) = line.strip_prefix("PROFILE64=") {
            if let Some(bytes) = base64_decode(v) {
                if let Ok(text) = String::from_utf8(bytes) {
                    let text = text.trim().to_string();
                    if !text.is_empty() {
                        state.profile_display = Some(text);
                    }
                }
            }
        } else if let Some(v) = line.strip_prefix("MASTER=") {
            state.master = match v.trim() {
                "On" => Some(true),
                "Off" => Some(false),
                _ => None,
            };
        }
    }
    state
}

fn query_ui_state() -> Result<UiState, String> {
    let output = run_powershell(PS_READ_STATE)?;
    Ok(parse_ui_state(&output))
}

// ---------------------------------------------------------------------------
// Profile cache (background, non-blocking for probe/refresh)
// ---------------------------------------------------------------------------

struct ProfileCache {
    value: Option<String>,
    last_success: Option<Instant>,
}

static PROFILE_CACHE: Mutex<Option<ProfileCache>> = Mutex::new(None);
static PROFILE_LAST_ATTEMPT: Mutex<Option<Instant>> = Mutex::new(None);
static PROFILE_QUERY_IN_PROGRESS: AtomicBool = AtomicBool::new(false);

fn cached_profile() -> Option<String> {
    PROFILE_CACHE
        .lock()
        .ok()
        .and_then(|guard| guard.as_ref().and_then(|c| c.value.clone()))
}

fn set_cached_profile(value: Option<String>) {
    if let Ok(mut guard) = PROFILE_CACHE.lock() {
        let cache = guard.get_or_insert(ProfileCache {
            value: None,
            last_success: None,
        });
        if value.is_some() {
            cache.value = value;
            cache.last_success = Some(Instant::now());
        } else if cache.value.is_none() {
            cache.last_success = Some(Instant::now());
        }
    }
}

fn spawn_profile_query() {
    let now = Instant::now();
    {
        let Ok(mut guard) = PROFILE_LAST_ATTEMPT.lock() else {
            return;
        };
        if let Some(last) = *guard {
            if now.duration_since(last) < PROFILE_QUERY_INTERVAL {
                return;
            }
        }
        *guard = Some(now);
    }
    if PROFILE_QUERY_IN_PROGRESS.swap(true, Ordering::SeqCst) {
        return;
    }
    std::thread::spawn(|| {
        if let Ok(state) = query_ui_state() {
            if let Some(display) = state.profile_display {
                let canonical = canonical_profile_id(&display).unwrap_or(display);
                set_cached_profile(Some(canonical));
            }
        }
        PROFILE_QUERY_IN_PROGRESS.store(false, Ordering::SeqCst);
    });
}

// ---------------------------------------------------------------------------
// Public API
// ---------------------------------------------------------------------------

/// Read-only probe of Sound Blaster Connect installation, processes and current state.
/// Cheap and non-blocking: profile is filled from a background UI Automation cache.
pub fn probe() -> SbConnectInfo {
    refresh()
}

pub fn refresh() -> SbConnectInfo {
    let installed = package_installed();
    let (app_running, service_running) = processes_cached();

    let endpoint = probe_default_endpoint();
    let enabled = if installed {
        read_enabled_for_endpoint(endpoint.id.as_deref())
    } else {
        None
    };

    if installed && app_running {
        spawn_profile_query();
    }
    let profile = cached_profile();
    let profiles = if installed { profile_ids() } else { Vec::new() };

    let mut info = SbConnectInfo {
        installed,
        app_running,
        service_running,
        enabled,
        profile,
        profiles,
        active_device: endpoint.name.or_else(|| Some(FALLBACK_DEFAULT_NAME.to_string())),
        notes: Vec::new(),
    };

    if !installed {
        info.notes.push(
            "未检测到 Sound Blaster Connect（CreativeTechnologyLtd.SoundBlasterConnect）UWP 包；请先安装 Creative 官方应用与 Creative APO 驱动。".to_string(),
        );
        return info;
    }

    info.notes.push(
        "Sound Blaster Connect 的音效由 Creative APO（Creative.SBConnect + MBAPO264.dll）接管默认播放设备，不是 Windows 音量控制。".to_string(),
    );
    info.notes.push(
        "主开关状态读取自默认播放端点 FX 属性 MasterOnOffFeatureId（{3C14ECCC-4A1F-47F7-91DD-BF45AF920A4D},0）；写操作通过 UI Automation 操作官方 UWP 应用（仪表面板 → BlasterX Acoustic Engine 按钮 / 配置文件列表），已实测会同步写入 Creative FX 属性并在关闭应用后保留。".to_string(),
    );
    info.notes.push(
        "Sound Blaster Connect 应用启动方式：explorer.exe shell:AppsFolder\\CreativeTechnologyLtd.SoundBlasterConnect_13fcda18mhdz2!App。".to_string(),
    );

    if !service_running {
        info.notes.push(
            "Creative.UWPRPCService（服务 UWPService）未运行：Creative FX 属性可能无法生效，可尝试以管理员身份启动 UWPService 服务。".to_string(),
        );
    }
    if !app_running {
        info.notes.push(
            "Sound Blaster Connect 应用当前未运行；调用 set_enabled / set_profile 会自动启动应用并在操作完成后关闭它（若由本模块启动）。当前配置文件需应用运行时才可实时读取。".to_string(),
        );
    }
    if enabled.is_none() {
        info.notes.push(
            "未能读取主开关状态：默认播放端点尚无 Creative FX 属性（先启动一次 Sound Blaster Connect 让其初始化 APO 状态）。".to_string(),
        );
    }
    info.notes.push(
        "未直接调用 Creative.UWPRPCService 的 RPC 接口（ncalrpc:HsaSampleRpcEndpoint，UUID 99fd6f77-7512-4b72-889e-6204c146ed57）：逆向确认 procs 17/19 为 EP/FXPropstoreGet 可读 FX 属性，但该接口依赖 MIDL ContextHandle 与阻塞式回调监听（proc 2），裸调用断开时会导致 UWPService 崩溃，故不用于生产代码。".to_string(),
    );

    info
}

/// Launch the Sound Blaster Connect UWP app through the shell AppsFolder activation.
pub fn launch_app() -> Result<(), String> {
    if !package_installed() {
        return Err("未安装 Sound Blaster Connect，无法启动应用".to_string());
    }
    let target = format!("shell:AppsFolder\\{APP_AUMID}");
    Command::new("explorer.exe")
        .arg(target)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .creation_flags(CREATE_NO_WINDOW)
        .spawn()
        .map_err(|e| format!("启动 Sound Blaster Connect 应用失败：{e}"))?;
    invalidate_proc_cache();
    Ok(())
}

/// Open the classic Windows Sound control panel (mmsys.cpl).
pub fn launch_audio_control_panel() -> Result<(), String> {
    Command::new("control.exe")
        .arg("mmsys.cpl")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .creation_flags(CREATE_NO_WINDOW)
        .spawn()
        .map_err(|e| format!("打开 Windows 声音控制面板失败：{e}"))?;
    Ok(())
}

fn ensure_app_ready() -> Result<bool, String> {
    if !package_installed() {
        return Err("未安装 Sound Blaster Connect（CreativeTechnologyLtd.SoundBlasterConnect）".to_string());
    }
    let initial = query_ui_state().unwrap_or(UiState {
        window: false,
        menu_ready: false,
        profile_display: None,
        master: None,
    });
    let mut launched_by_us = false;
    if initial.window && initial.menu_ready {
        return Ok(false);
    }
    let (app_running, _) = processes_cached();
    if !initial.window && !app_running {
        launch_app()?;
        launched_by_us = true;
    }
    let deadline = Instant::now() + Duration::from_secs(20);
    loop {
        if let Ok(state) = query_ui_state() {
            if state.window && state.menu_ready {
                return Ok(launched_by_us);
            }
        }
        if Instant::now() >= deadline {
            if launched_by_us {
                let _ = run_powershell(PS_CLOSE_APP);
                invalidate_proc_cache();
            }
            return Err("无法检测到 Sound Blaster Connect 主窗口（启动超时）。请先手动打开一次 Sound Blaster Connect 应用，确认其能正常显示后再重试。".to_string());
        }
        std::thread::sleep(Duration::from_millis(500));
    }
}

fn close_app_if_launched(launched_by_us: bool) {
    if !launched_by_us {
        return;
    }
    let _ = run_powershell(PS_CLOSE_APP);
    let deadline = Instant::now() + Duration::from_secs(4);
    loop {
        std::thread::sleep(Duration::from_millis(250));
        invalidate_proc_cache();
        let (app_running, _) = processes_cached();
        if !app_running || Instant::now() >= deadline {
            break;
        }
    }
    invalidate_proc_cache();
}

fn wait_enabled(expected: bool, timeout: Duration) -> bool {
    let deadline = Instant::now() + timeout;
    loop {
        let endpoint = probe_default_endpoint();
        if let Some(value) = read_enabled_for_endpoint(endpoint.id.as_deref()) {
            if value == expected {
                return true;
            }
        }
        if Instant::now() >= deadline {
            return false;
        }
        std::thread::sleep(Duration::from_millis(120));
    }
}

/// Turn the Sound Blaster "BlasterX Acoustic Engine" master switch on/off via UI Automation
/// of the official UWP app, then verify the Creative FX property took effect.
pub fn set_enabled(on: bool) -> Result<(), String> {
    let launched = ensure_app_ready()?;
    let target = if on { "On" } else { "Off" };
    let script = PS_SET_ENABLED.replace("__TARGET_B64__", &b64_utf8(target));
    let output = match run_powershell(&script) {
        Ok(o) => o,
        Err(e) => {
            close_app_if_launched(launched);
            return Err(format!("切换 Sound Blaster 主开关失败：{e}"));
        }
    };
    let ok = output
        .lines()
        .any(|line| matches!(line.trim(), "OK already" | "OK toggled"));
    if !ok {
        close_app_if_launched(launched);
        let detail = output
            .lines()
            .find(|line| line.trim_start().starts_with("ERR"))
            .map(|line| line.trim().to_string())
            .unwrap_or_else(|| output.trim().to_string());
        return Err(format!("切换 Sound Blaster 主开关失败：{}", if detail.is_empty() { "未找到主开关控件".to_string() } else { detail }));
    }
    let verified = wait_enabled(on, Duration::from_secs(3));
    close_app_if_launched(launched);
    if !verified {
        return Err(format!(
            "已操作 Sound Blaster 应用主开关，但未能从 Creative FX 属性确认状态变为{}；请打开应用检查当前状态。",
            if on { "开启" } else { "关闭" }
        ));
    }
    Ok(())
}

fn profile_display_matches(state: &UiState, display: &str, canonical: &str) -> bool {
    match state.profile_display.as_deref() {
        Some(name) => name == display || name.eq_ignore_ascii_case(canonical),
        None => false,
    }
}

/// Switch the active SBX profile by selecting it in the official app's profile list via UI
/// Automation. Accepts canonical IDs (e.g. "Gaming", "Cinema", "Concert", "Night", "Neutral")
/// and common aliases such as "game", "movie/theater", "music", "direct".
pub fn set_profile(profile: &str) -> Result<(), String> {
    let canonical = canonical_profile_id(profile).ok_or_else(|| {
        format!(
            "未知的 Sound Blaster 配置文件“{profile}”；可用配置：{}",
            profile_ids().join(" / ")
        )
    })?;
    let launched = ensure_app_ready()?;
    let display = localized_profile_name(&canonical).unwrap_or_else(|| canonical.clone());
    let script = PS_SET_PROFILE
        .replace("__NAME_B64__", &b64_utf8(&display))
        .replace("__ID_B64__", &b64_utf8(&canonical));
    let output = match run_powershell(&script) {
        Ok(o) => o,
        Err(e) => {
            close_app_if_launched(launched);
            return Err(format!("切换 Sound Blaster 配置文件失败：{e}"));
        }
    };
    let ok = output
        .lines()
        .any(|line| matches!(line.trim(), "OK already" | "OK selected" | "WARN selected-unverified"));
    if !ok {
        close_app_if_launched(launched);
        let detail = output
            .lines()
            .find(|line| line.trim_start().starts_with("ERR"))
            .map(|line| line.trim().to_string())
            .unwrap_or_else(|| output.trim().to_string());
        return Err(format!("切换 Sound Blaster 配置文件失败：{}", if detail.is_empty() { "未找到配置文件列表".to_string() } else { detail }));
    }
    // Verify via UI tree; selection can take a moment while the app applies the profile.
    let mut verified = false;
    let deadline = Instant::now() + Duration::from_secs(3);
    loop {
        if let Ok(state) = query_ui_state() {
            if profile_display_matches(&state, &display, &canonical) {
                verified = true;
                break;
            }
        }
        if Instant::now() >= deadline {
            break;
        }
        std::thread::sleep(Duration::from_millis(250));
    }
    if verified {
        set_cached_profile(Some(canonical.clone()));
    }
    close_app_if_launched(launched);
    if !verified {
        return Err(format!(
            "已请求切换到配置文件“{canonical}”，但未能在应用界面确认选中状态；请打开 Sound Blaster Connect 检查。"
        ));
    }
    Ok(())
}
