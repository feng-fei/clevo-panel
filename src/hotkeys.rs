//! User-mode Clevo hotkey listener (reverse-engineered from HkeyTray.exe / HotkeyService.exe).
//!
//! Event path (verified in HkeyTray.exe IL):
//!   1. HPP firmware raises WMI event class `CLEVO_EVENT` (root\WMI, GUID ABBC0F6B-...).
//!   2. HkeyTray subscribes with ManagementEventWatcher "SELECT * FROM CLEVO_EVENT".
//!   3. On each notification it invokes `CLEVO_GET.GetEvent` on
//!      `CLEVO_GET.InstanceName="ACPI\\PNP0C14\\0_0"`; the returned `Data` UInt32 is the
//!      hotkey event code handled by the switch in Form1's HandleCustomEvent closure.
//!
//! The kernel keyboard filter HKKbdFltr.sys / HKMouFltr.sys is the Insyde "HotKey Filter"
//! macro/filter driver (HKFltrLib / HKClipSvc). HkeyTray never talks to it; Fn hotkeys and
//! special buttons come through the ACPI-WMI CLEVO_EVENT interface, so no driver is needed.
//! Standard keys (display brightness, volume/mute, Fn-lock, sleep/airplane on most models)
//! are also emitted by the EC/HID stack as normal OS keys; original HkeyTray explicitly
//! ignores WMI 0xFA/0xFB (volume/mute) and 0xF4 (airplane) so it does not double-handle them.

use std::os::windows::process::CommandExt;
use std::ffi::c_void;
use std::process::{Command, Stdio};
use std::ptr;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::mpsc::{self, Sender};
use std::sync::{Mutex, PoisonError};
use std::thread;

use windows::core::{w, BSTR, GUID, HRESULT, Interface};
use windows::Win32::Foundation::{E_NOINTERFACE, S_OK};
use windows::Win32::System::Com::{
    CoCreateInstance, CoInitializeEx, CoInitializeSecurity, CoSetProxyBlanket, CoUninitialize,
    CLSCTX_INPROC_SERVER, COINIT_MULTITHREADED, EOAC_NONE, RPC_C_AUTHN_LEVEL_CALL,
    RPC_C_AUTHN_LEVEL_DEFAULT, RPC_C_IMP_LEVEL_IMPERSONATE,
};
use windows::Win32::System::Variant::{
    VARIANT, VT_BOOL, VT_BSTR, VT_I1, VT_I2, VT_I4, VT_I8, VT_UI1, VT_UI2, VT_UI4, VT_UI8,
};
use windows::Win32::System::Wmi::{
    IWbemClassObject, IWbemLocator, IWbemObjectSink, IWbemServices, WBEM_GENERIC_FLAG_TYPE,
    WbemLocator,
};
use windows::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DispatchMessageW, GetMessageW, KillTimer, MSG, SetTimer, TranslateMessage,
    WM_TIMER, WINDOW_EX_STYLE, WS_POPUP,
};

use crate::ec;
use crate::types::EcPowerMode;

const INSTANCE_PATH: &str = "CLEVO_GET.InstanceName=\"ACPI\\\\PNP0C14\\\\0_0\"";
const CLEVO_EVENT_QUERY: &str = "SELECT * FROM CLEVO_EVENT";
const RETRY_TIMER_ID: usize = 0x434C_564F;
const RETRY_INTERVAL_MS: u32 = 5_000;
const CREATE_NO_WINDOW: u32 = 0x0800_0000;

#[repr(C)]
struct LastInputInfo {
    cb_size: u32,
    dw_time: u32,
}

#[link(name = "user32")]
extern "system" {
    fn GetLastInputInfo(plii: *mut LastInputInfo) -> i32;
}

#[link(name = "kernel32")]
extern "system" {
    fn GetTickCount() -> u32;
}

fn idle_ms() -> Option<u64> {
    let mut info = LastInputInfo {
        cb_size: std::mem::size_of::<LastInputInfo>() as u32,
        dw_time: 0,
    };
    let ok = unsafe { GetLastInputInfo(&mut info) };
    if ok == 0 {
        return None;
    }
    let now = unsafe { GetTickCount() };
    Some(now.wrapping_sub(info.dw_time) as u64)
}

/// EC independently turns the keyboard backlight off after `kb_sleep_secs` of no
/// user input, without changing the stored brightness level. Detect that state via
/// the system-wide last-input tick so the next backlight key wakes the LEDs instead
/// of treating the still-stored level as "already on".
fn kb_asleep(snap: &crate::types::EcSnapshot, level: u8) -> bool {
    if level == 0 {
        return false;
    }
    let Some(secs) = snap.kb_sleep_secs.filter(|s| *s > 0) else {
        return false;
    };
    match idle_ms() {
        Some(age) => age >= (secs as u64) * 1000,
        None => false,
    }
}

static STARTED: AtomicBool = AtomicBool::new(false);
static KEY_SEQ: AtomicU32 = AtomicU32::new(0);
static LAST_KEY_TICK: AtomicU32 = AtomicU32::new(0);

type KeyboardHookProc = unsafe extern "system" fn(i32, usize, isize) -> isize;

#[repr(C)]
struct KbdLlHookStruct {
    vk_code: u32,
    scan_code: u32,
    flags: u32,
    time: u32,
    dw_extra_info: usize,
}

#[link(name = "user32")]
extern "system" {
    fn SetWindowsHookExW(
        idhook: i32,
        lpfn: Option<KeyboardHookProc>,
        hmod: *mut c_void,
        thread_id: u32,
    ) -> *mut c_void;
    fn CallNextHookEx(
        hhk: *mut c_void,
        ncode: i32,
        wparam: usize,
        lparam: isize,
    ) -> isize;
}

const WH_KEYBOARD_LL: i32 = 13;

unsafe extern "system" fn keyboard_hook(code: i32, wparam: usize, lparam: isize) -> isize {
    if code >= 0 && lparam != 0 {
        // WM_KEYDOWN=0x100, WM_SYSKEYDOWN=0x104
        if wparam as u32 == 0x100 || wparam as u32 == 0x104 {
            let _info = &*(lparam as *const KbdLlHookStruct);
            LAST_KEY_TICK.store(unsafe { GetTickCount() }, Ordering::Relaxed);
            KEY_SEQ.fetch_add(1, Ordering::Relaxed);
        }
    }
    unsafe { CallNextHookEx(ptr::null_mut(), code, wparam, lparam) }
}

/// When EC has slept the keyboard backlight, the next physical key press should
/// turn it back on without needing a dedicated backlight hotkey. A low-level
/// keyboard hook timestamps every key press; this monitor notices the first key
/// after an idle period >= the configured EC sleep timeout and re-applies the
/// stored brightness/mode/colors through SetKBLED.
fn start_kb_auto_wake() {
    if std::env::var_os("CLEVO_NO_KB_AUTOWAKE").is_some() {
        return;
    }
    let spawned = thread::Builder::new()
        .name("clevo-kb-autowake".into())
        .spawn(|| {
            let now = || unsafe { GetTickCount() };
            let mut prev_tick = now();
            let mut prev_seq = KEY_SEQ.load(Ordering::Relaxed);
            loop {
                thread::sleep(std::time::Duration::from_millis(120));
                let secs = ec::kb_sleep_secs();
                let seq = KEY_SEQ.load(Ordering::Relaxed);
                if seq == prev_seq {
                    // Keep the baseline fresh while auto-sleep is disabled, and avoid
                    // treating a long idle gap before the feature was enabled as typing.
                    if secs == 0 {
                        prev_tick = now();
                    }
                    continue;
                }
                prev_seq = seq;
                let tick = LAST_KEY_TICK.load(Ordering::Relaxed);
                let elapsed = tick.wrapping_sub(prev_tick);
                prev_tick = tick;
                if secs == 0 || elapsed < secs.saturating_mul(1000) {
                    continue;
                }
                // EC's inactivity timer elapsed while typing stopped; the next key
                // is the wake trigger. Re-apply the stored backlight state.
                let snap = ec::snapshot();
                let level = snap
                    .kb_level
                    .or_else(|| snap.kb_brightness.map(|v| v.min(4) as u8))
                    .unwrap_or(0)
                    .min(4);
                if level == 0 {
                    continue;
                }
                let mode = snap.kb_mode.unwrap_or(0);
                let left = snap.kb_left.unwrap_or([255, 255, 255]);
                let mid = snap.kb_mid.unwrap_or([255, 255, 255]);
                let right = snap.kb_right.unwrap_or([255, 255, 255]);
                match ec::set_kb_state(level, mode, left, mid, right) {
                    Ok(()) => set_last(format!(
                        "keyboard backlight auto-wake on key press (level {level})"
                    )),
                    Err(e) => set_last(format!("keyboard backlight auto-wake failed: {e}")),
                }
            }
        });
    if let Err(e) = spawned {
        set_last(format!("keyboard auto-wake thread failed: {e}"));
    }
}

static ENABLED: AtomicBool = AtomicBool::new(true);
static LAST_EVENT: Mutex<Option<String>> = Mutex::new(None);

/// Reverse-engineered WMI event codes from HkeyTray.exe (Form1.HandleCustomEvent switch).
/// (code, short name, handling in this module)
pub const HOTKEYS: &[(u32, &str, &str)] = &[
    (0x51, "lock-gpu-base", "observed; not implemented"),
    (0x52, "release-lock-gpu-base", "observed; not implemented"),
    (0x54, "aux-switch (GPU/mux)", "observed; not implemented"),
    (0x55, "wireless/rfkill notify to CC", "observed; not implemented"),
    (0x59, "cycle power mode", "implemented: ec::set_power_mode"),
    (0x5A, "notify CC 0x0E", "observed; not implemented"),
    (0x5B, "notify CC 0x11", "observed; not implemented"),
    (0x63, "ESS beep stop", "observed; not implemented"),
    (0x68, "APP status trigger", "observed; not implemented"),
    (0x69, "clear CPU limit", "observed; not implemented"),
    (0x6A, "fan MaxQ mode", "implemented: ec::set_fan_mode(MaxQ)"),
    (0x6B, "fan Custom mode", "observed: EC SetFanMode(6); needs a curve, skipped"),
    (0x6C, "USB rescan (rescan.exe)", "observed; not implemented"),
    (0x6D, "clear GPU limit", "observed; not implemented"),
    (0x6E, "release APP check", "observed; not implemented"),
    (0x70, "fan Auto mode", "implemented: ec::set_fan_mode(Auto)"),
    (0x71, "runwork.exe 1", "observed; not implemented"),
    (0x74, "logo LED zone toggle", "observed; not implemented"),
    (0x75, "logo LED zone toggle", "observed; not implemented"),
    (0x7B, "ComboKey/FlexiKey toggle", "observed; not implemented"),
    (0x7C, "screen rotate vertical", "observed; not implemented"),
    (0x81, "keyboard backlight down", "implemented: ec::set_kb_state"),
    (0x82, "keyboard backlight up", "implemented: ec::set_kb_state"),
    (0x83, "keyboard LED cycle / open CC", "observed: launches/toggles cc.exe; not implemented"),
    (0x84, "Windows Recovery control.exe", "observed; not implemented"),
    (0x85, "no-op on Win8 only", "observed; ignored"),
    (0x87, "battery charge off indicator", "observed: OSD/state only, no EC write"),
    (0x88, "battery charge on indicator", "observed: OSD/state only, no EC write"),
    (0x89, "keyboard LED part toggle", "observed; not implemented"),
    (0x8A, "white KB brightness cycle", "implemented as backlight up step"),
    (0x8B, "keyboard LED part 1 toggle", "observed; not implemented"),
    (0x8C, "keyboard LED part 2 toggle", "observed; not implemented"),
    (0x8D, "keyboard LED part 3 toggle", "observed; not implemented"),
    (0x8E, "keyboard LED part 4/lightbar toggle", "observed; not implemented"),
    (0x8F, "fan Max mode", "implemented: ec::set_fan_mode(Max)"),
    (0x92, "ESS beep start", "observed; not implemented"),
    (0x94, "display switch (Win+P)", "implemented: launches displayswitch.exe"),
    (0x95, "CC toggle", "observed: launches/toggles cc.exe; not implemented"),
    (0x9E, "keyboard backlight toggle", "implemented: ec::set_kb_state"),
    (0x9F, "keyboard backlight toggle", "implemented: ec::set_kb_state"),
    (0xA6, "docking in", "observed; not implemented"),
    (0xA7, "docking out", "observed; not implemented"),
    (0xB8, "GPS off", "observed; not implemented"),
    (0xB9, "GPS on", "observed; not implemented"),
    (0xBA, "beeper on", "observed; not implemented"),
    (0xBB, "beeper off", "observed; not implemented"),
    (0xC0, "lid close action", "observed; ignored (Windows handles lid)"),
    (0xC7, "NumLock off LED event", "observed; not implemented"),
    (0xC8, "NumLock on LED event", "observed; not implemented"),
    (0xC9, "CapsLock off LED event", "observed; not implemented"),
    (0xCA, "CapsLock on LED event", "observed; not implemented"),
    (0xCB, "ScrollLock off LED event", "observed; not implemented"),
    (0xCC, "ScrollLock on LED event", "observed; not implemented"),
    (0xD7, "FlexiKey hook timer start", "observed; not implemented"),
    (0xDE, "silent mode on indicator", "observed; not implemented"),
    (0xDF, "silent mode off indicator", "observed; not implemented"),
    (0xEA, "3G off", "observed; not implemented"),
    (0xEB, "3G on", "observed; not implemented"),
    (0xF4, "airplane mode key", "observed: ignored by HkeyTray, OS handles standard key"),
    (0xF5, "no-op on Win8 only", "observed; ignored"),
    (0xF6, "camera off", "implemented: ec::set_camera(false)"),
    (0xF7, "camera on", "implemented: ec::set_camera(true)"),
    (0xF8, "TenKey off LED event", "observed; not implemented"),
    (0xF9, "TenKey on LED event", "observed; not implemented"),
    (0xFA, "volume key event", "observed: ignored by HkeyTray, OS handles volume"),
    (0xFB, "mute/volume key event", "observed: ignored on Win10, OS handles volume"),
    (0xFC, "touchpad toggle", "implemented: ec::set_touchpad"),
    (0xFD, "touchpad toggle", "implemented: ec::set_touchpad"),
    (0x12D, "FlexiAccess on", "observed; not implemented"),
    (0x12E, "FlexiAccess off", "observed; not implemented"),
    (0x12F, "GC on", "observed; not implemented"),
    (0x130, "GC off", "observed; not implemented"),
    (0x162, "ESS beep type 1", "observed; not implemented"),
    (0x262, "ESS beep type 2", "observed; not implemented"),
    (0x462, "ESS beep type 4", "observed; not implemented"),
    (0x1062, "ESS beep type 16", "observed; not implemented"),
    (0x2062, "ESS beep type 32", "observed; not implemented"),
    (0x4062, "ESS beep type 64", "observed; not implemented"),
    (0x8062, "ESS beep type 128", "observed; not implemented"),
];

fn enabled_file() -> Option<std::path::PathBuf> {
    std::env::var_os("LOCALAPPDATA")
        .map(|p| std::path::PathBuf::from(p).join("ClevoPanel").join("hotkeys.txt"))
}

fn load_enabled() -> bool {
    enabled_file()
        .and_then(|p| std::fs::read_to_string(p).ok())
        .map(|s| s.trim() != "0")
        .unwrap_or(true)
}

/// Enable or disable execution of hotkey actions (listening continues for diagnostics).
/// The choice is persisted under %LOCALAPPDATA%\ClevoPanel\hotkeys.txt so users who keep
/// the original Clevo Hotkey/HkeyTray stack can avoid double-handling without losing the
/// diagnostic event log.
pub fn set_enabled(on: bool) {
    ENABLED.store(on, Ordering::SeqCst);
    if let Some(path) = enabled_file() {
        if let Some(parent) = path.parent() {
            let _ = std::fs::create_dir_all(parent);
        }
        let _ = std::fs::write(path, if on { "1" } else { "0" });
    }
}

/// Whether hotkey actions are currently executed.
pub fn enabled() -> bool {
    ENABLED.load(Ordering::SeqCst)
}

/// Last decoded WMI hotkey event / diagnostic line, for UI or debugging.
pub fn last_event() -> Option<String> {
    LAST_EVENT
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .clone()
}

/// Start the user-mode Clevo WMI hotkey listener. Idempotent.
pub fn start() {
    if STARTED.swap(true, Ordering::SeqCst) {
        return;
    }
    ENABLED.store(load_enabled(), Ordering::SeqCst);

    let (tx, rx) = mpsc::channel::<()>();

    // Worker thread: fetch the event code via CLEVO_GET.GetEvent and run the action off
    // the WMI callback thread so slow WMI/EC/PowerShell actions never stall the sink.
    let worker_spawned = thread::Builder::new()
        .name("clevo-hotkey-worker".to_string())
        .spawn(move || worker_loop(rx));
    if worker_spawned.is_err() {
        set_last("hotkey worker thread spawn failed");
        STARTED.store(false, Ordering::SeqCst);
        return;
    }

    // Listener thread: COM MTA subscription + hidden top-level window message loop.
    let listener_spawned = thread::Builder::new()
        .name("clevo-hotkey-wmi".to_string())
        .spawn(move || listener_loop(tx));
    if listener_spawned.is_err() {
        set_last("hotkey listener thread spawn failed");
        STARTED.store(false, Ordering::SeqCst);
    }
}

fn set_last(text: impl Into<String>) {
    *LAST_EVENT
        .lock()
        .unwrap_or_else(PoisonError::into_inner) = Some(text.into());
}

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

fn connect_wmi(namespace: &str) -> Result<IWbemServices, String> {
    unsafe {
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
            .map_err(|e| format!("CoCreateInstance(WbemLocator): {e}"))?;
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
            .map_err(|e| format!("ConnectServer({namespace}): {e}"))?;
        let _ = CoSetProxyBlanket(
            &services,
            10,
            0,
            windows::core::PCWSTR::null(),
            RPC_C_AUTHN_LEVEL_CALL,
            RPC_C_IMP_LEVEL_IMPERSONATE,
            None,
            EOAC_NONE,
        );
        Ok(services)
    }
}

struct ClevoWmi {
    services: IWbemServices,
    class: Option<IWbemClassObject>,
}

impl ClevoWmi {
    fn open() -> Result<Self, String> {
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

    fn get_event(&self) -> Result<u32, String> {
        unsafe {
            let name = BSTR::from("GetEvent");
            let in_params = match &self.class {
                Some(class) => {
                    let mut in_sig: Option<IWbemClassObject> = None;
                    let mut out_sig: Option<IWbemClassObject> = None;
                    class
                        .GetMethod(&name, 0, &mut in_sig, &mut out_sig)
                        .map_err(|e| format!("GetMethod(GetEvent): {e}"))?;
                    match in_sig {
                        Some(sig) => Some(
                            sig.SpawnInstance(0)
                                .map_err(|e| format!("SpawnInstance(GetEvent): {e}"))?,
                        ),
                        None => None,
                    }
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
                .map_err(|e| format!("ExecMethod(GetEvent): {e}"))?;
            let out = out_params.ok_or_else(|| "GetEvent returned no data".to_string())?;
            let mut value = VARIANT::default();
            out.Get(&BSTR::from("Data"), 0, &mut value, None, None)
                .map_err(|e| format!("GetEvent.Data: {e}"))?;
            variant_to_u32(&value).ok_or_else(|| "GetEvent.Data is not numeric".to_string())
        }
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
        None
    }
}

// Minimal hand-written COM object implementing IWbemObjectSink without the
// #[implement] macro (that macro emits ::windows_core paths, while this crate
// depends only on the `windows` facade crate).
const IID_IUNKNOWN: GUID = GUID::from_u128(0x0000_0000_0000_0000_c000_0000_0000_0046);
const IID_IWBEM_OBJECT_SINK: GUID = GUID::from_u128(0x7c85_7801_7381_11cf_884d_00aa_004b_2e24);

#[repr(C)]
struct SinkVtbl {
    query_interface: unsafe extern "system" fn(*mut c_void, *const GUID, *mut *mut c_void) -> HRESULT,
    add_ref: unsafe extern "system" fn(*mut c_void) -> u32,
    release: unsafe extern "system" fn(*mut c_void) -> u32,
    indicate: unsafe extern "system" fn(*mut c_void, i32, *const *mut c_void) -> HRESULT,
    set_status: unsafe extern "system" fn(
        *mut c_void,
        i32,
        HRESULT,
        *mut c_void,
        *mut c_void,
    ) -> HRESULT,
}

static SINK_VTBL: SinkVtbl = SinkVtbl {
    query_interface: sink_query_interface,
    add_ref: sink_add_ref,
    release: sink_release,
    indicate: sink_indicate,
    set_status: sink_set_status,
};

#[repr(C)]
struct HotkeySink {
    vtbl: *const SinkVtbl,
    refs: std::sync::atomic::AtomicUsize,
    tx: Mutex<Sender<()>>,
}

impl HotkeySink {
    fn create(tx: Sender<()>) -> IWbemObjectSink {
        let raw = Box::into_raw(Box::new(HotkeySink {
            vtbl: &SINK_VTBL,
            refs: std::sync::atomic::AtomicUsize::new(1),
            tx: Mutex::new(tx),
        }));
        unsafe { IWbemObjectSink::from_raw(raw.cast::<c_void>()) }
    }
}

unsafe extern "system" fn sink_query_interface(
    this: *mut c_void,
    riid: *const GUID,
    ppv: *mut *mut c_void,
) -> HRESULT {
    if ppv.is_null() {
        return E_NOINTERFACE;
    }
    *ppv = std::ptr::null_mut();
    if this.is_null() || riid.is_null() {
        return E_NOINTERFACE;
    }
    let iid = *riid;
    if iid == IID_IUNKNOWN || iid == IID_IWBEM_OBJECT_SINK {
        sink_add_ref(this);
        *ppv = this;
        S_OK
    } else {
        E_NOINTERFACE
    }
}

unsafe extern "system" fn sink_add_ref(this: *mut c_void) -> u32 {
    if this.is_null() {
        return 0;
    }
    let obj = &*(this as *const HotkeySink);
    obj.refs.fetch_add(1, Ordering::SeqCst) as u32 + 1
}

unsafe extern "system" fn sink_release(this: *mut c_void) -> u32 {
    if this.is_null() {
        return 0;
    }
    let obj = &*(this as *const HotkeySink);
    let prev = obj.refs.fetch_sub(1, Ordering::SeqCst);
    if prev <= 1 {
        if prev == 1 {
            drop(Box::from_raw(this as *mut HotkeySink));
        }
        0
    } else {
        (prev - 1) as u32
    }
}

unsafe extern "system" fn sink_indicate(
    this: *mut c_void,
    _lobjectcount: i32,
    _apobjarray: *const *mut c_void,
) -> HRESULT {
    if !this.is_null() {
        let obj = &*(this as *const HotkeySink);
        if let Ok(tx) = obj.tx.lock() {
            let _ = tx.send(());
        }
    }
    S_OK
}

unsafe extern "system" fn sink_set_status(
    _this: *mut c_void,
    _lflags: i32,
    hresult: HRESULT,
    _strparam: *mut c_void,
    _pobjparam: *mut c_void,
) -> HRESULT {
    if hresult.0 < 0 {
        set_last(format!(
            "CLEVO_EVENT subscription status error 0x{:08X}",
            hresult.0 as u32
        ));
    }
    S_OK
}

fn subscribe(tx: Sender<()>) -> Result<(IWbemServices, IWbemObjectSink), String> {
    let services = connect_wmi("ROOT\\WMI")?;
    let sink = HotkeySink::create(tx);
    unsafe {
        services
            .ExecNotificationQueryAsync(
                &BSTR::from("WQL"),
                &BSTR::from(CLEVO_EVENT_QUERY),
                WBEM_GENERIC_FLAG_TYPE(0),
                None,
                &sink,
            )
            .map_err(|e| format!("ExecNotificationQueryAsync(CLEVO_EVENT): {e}"))?;
    }
    Ok((services, sink))
}

fn listener_loop(tx: Sender<()>) {
    let _com = ComGuard::init();

    // Hidden top-level window so this thread owns a normal Win32 message loop.
    let hwnd = unsafe {
        CreateWindowExW(
            WINDOW_EX_STYLE(0),
            w!("STATIC"),
            w!("ClevoPanelHotkeys"),
            WS_POPUP,
            0,
            0,
            0,
            0,
            None,
            None,
            None,
            None,
        )
    }
    .ok();

    // Low-level keyboard hook used only to timestamp key presses for automatic
    // backlight wake after EC sleep. It must be installed on this message-loop thread.
    if hwnd.is_some() {
        unsafe {
            let _hook = SetWindowsHookExW(WH_KEYBOARD_LL, Some(keyboard_hook), ptr::null_mut(), 0);
            if _hook.is_null() {
                set_last("keyboard wake hook install failed");
            }
        }
    }
    start_kb_auto_wake();

    let mut keepalive: Option<(IWbemServices, IWbemObjectSink)> = None;
    if let Err(e) = try_subscribe(&tx, &mut keepalive) {
        set_last(format!("WMI subscribe pending: {e}"));
        if let Some(h) = hwnd {
            unsafe {
                SetTimer(Some(h), RETRY_TIMER_ID, RETRY_INTERVAL_MS, None);
            }
        }
    }

    if let Some(h) = hwnd {
        let mut msg = MSG::default();
        unsafe {
            while GetMessageW(&mut msg, None, 0, 0).0 > 0 {
                if msg.message == WM_TIMER && msg.wParam.0 == RETRY_TIMER_ID {
                    if keepalive.is_none() {
                        if try_subscribe(&tx, &mut keepalive).is_ok() {
                            let _ = KillTimer(Some(h), RETRY_TIMER_ID);
                        }
                    }
                    continue;
                }
                let _ = TranslateMessage(&msg);
                DispatchMessageW(&msg);
            }
        }
    } else {
        // Fallback if window creation is unavailable: keep the WMI sink alive and retry.
        loop {
            if keepalive.is_none() {
                if try_subscribe(&tx, &mut keepalive).is_ok() {
                    break;
                }
            }
            thread::sleep(std::time::Duration::from_millis(RETRY_INTERVAL_MS as u64));
        }
        // Keep COM interfaces alive forever (process-lifetime listener).
        let _keep = keepalive;
        loop {
            thread::sleep(std::time::Duration::from_secs(3600));
        }
    }
    drop(keepalive);
}

fn try_subscribe(
    tx: &Sender<()>,
    keepalive: &mut Option<(IWbemServices, IWbemObjectSink)>,
) -> Result<(), String> {
    if keepalive.is_some() {
        return Ok(());
    }
    let pair = subscribe(tx.clone())?;
    *keepalive = Some(pair);
    set_last("CLEVO_EVENT listener ready");
    Ok(())
}

fn worker_loop(rx: mpsc::Receiver<()>) {
    let _com = ComGuard::init();
    let mut wmi: Option<ClevoWmi> = None;

    while rx.recv().is_ok() {
        if wmi.is_none() {
            match ClevoWmi::open() {
                Ok(conn) => wmi = Some(conn),
                Err(e) => {
                    set_last(format!("CLEVO_GET open failed: {e}"));
                    continue;
                }
            }
        }
        let Some(conn) = wmi.as_ref() else { continue };
        let code = match conn.get_event() {
            Ok(code) => code,
            Err(e) => {
                set_last(format!("GetEvent failed: {e}"));
                wmi = None;
                continue;
            }
        };
        handle_event_code(code);
    }
}

fn handle_event_code(code: u32) {
    let label = event_label(code);
    let on = enabled();
    let mut line = format!("event 0x{code:X} ({code}) {label}");
    if !on {
        line.push_str(" -> disabled");
        set_last(line);
        return;
    }
    match apply_action(code) {
        Some(Ok(msg)) => line.push_str(&format!(" -> {msg}")),
        Some(Err(e)) => line.push_str(&format!(" -> error: {e}")),
        None => line.push_str(" -> log only"),
    }
    set_last(line);
}

fn event_label(code: u32) -> &'static str {
    HOTKEYS
        .iter()
        .find(|(c, _, _)| *c == code)
        .map(|(_, name, _)| *name)
        .unwrap_or("unknown")
}

fn apply_action(code: u32) -> Option<Result<String, String>> {
    match code {
        0x81 => Some(kb_backlight_step(-1)),
        0x82 | 0x8A => Some(kb_backlight_step(1)),
        0x9E | 0x9F => Some(kb_backlight_toggle()),
        0x59 => Some(cycle_power_mode()),
        0x6A => Some(
            ec::set_fan_mode(crate::types::EcFanMode::MaxQ).map(|_| "fan mode MaxQ".to_string()),
        ),
        0x70 => Some(
            ec::set_fan_mode(crate::types::EcFanMode::Auto).map(|_| "fan mode Auto".to_string()),
        ),
        0x8F => Some(
            ec::set_fan_mode(crate::types::EcFanMode::Max).map(|_| "fan mode Max".to_string()),
        ),
        0x94 => Some(launch_display_switch()),
        0xF6 => Some(ec::set_camera(false).map(|_| "camera off".to_string())),
        0xF7 => Some(ec::set_camera(true).map(|_| "camera on".to_string())),
        0xFC | 0xFD => Some(toggle_touchpad()),
        _ => None,
    }
}

fn kb_backlight_step(delta: i32) -> Result<String, String> {
    let snap = ec::snapshot();
    let level = snap
        .kb_level
        .or_else(|| snap.kb_brightness.map(|v| v.min(4) as u8))
        .unwrap_or(0)
        .min(4);
    let mode = snap.kb_mode.unwrap_or(0);
    let left = snap.kb_left.unwrap_or([255, 255, 255]);
    let mid = snap.kb_mid.unwrap_or([255, 255, 255]);
    let right = snap.kb_right.unwrap_or([255, 255, 255]);
    if kb_asleep(&snap, level) {
        ec::set_kb_state(level, mode, left, mid, right)?;
        return Ok(format!("keyboard backlight wake from sleep (level {level})"));
    }
    let next = (level as i32 + delta).clamp(0, 4) as u8;
    if next == level {
        // At max (or min) while awake: re-assert the level so a just-slept EC is woken
        // even if the idle-time heuristic missed the exact sleep boundary.
        if delta > 0 && level == 4 {
            ec::set_kb_state(level, mode, left, mid, right)?;
            return Ok("keyboard backlight re-asserted (level 4)".to_string());
        }
        return Ok(format!("keyboard backlight unchanged (level {level})"));
    }
    ec::set_kb_state(next, mode, left, mid, right)?;
    Ok(format!("keyboard backlight level {level} -> {next}"))
}

fn kb_backlight_toggle() -> Result<String, String> {
    let snap = ec::snapshot();
    let level = snap
        .kb_level
        .or_else(|| snap.kb_brightness.map(|v| v.min(4) as u8))
        .unwrap_or(0)
        .min(4);
    let mode = snap.kb_mode.unwrap_or(0);
    let left = snap.kb_left.unwrap_or([255, 255, 255]);
    let mid = snap.kb_mid.unwrap_or([255, 255, 255]);
    let right = snap.kb_right.unwrap_or([255, 255, 255]);
    if kb_asleep(&snap, level) {
        ec::set_kb_state(level, mode, left, mid, right)?;
        return Ok(format!("keyboard backlight wake from sleep (level {level})"));
    }
    let next = if level > 0 { 0 } else { 4 };
    ec::set_kb_state(next, mode, left, mid, right)?;
    Ok(format!("keyboard backlight {level} -> {next}"))
}

fn toggle_touchpad() -> Result<String, String> {
    let snap = ec::snapshot();
    let on = snap
        .touchpad_on
        .ok_or_else(|| "touchpad state unavailable".to_string())?;
    ec::set_touchpad(!on)?;
    Ok(format!("touchpad {}", if on { "off" } else { "on" }))
}

fn cycle_power_mode() -> Result<String, String> {
    let snap = ec::snapshot();
    let current = snap.power_mode.unwrap_or(EcPowerMode::Entertainment);
    // Original HkeyTray order: entertainment -> quiet -> power saving -> performance -> entertainment.
    let next = match current {
        EcPowerMode::Entertainment => EcPowerMode::Quiet,
        EcPowerMode::Quiet => EcPowerMode::PowerSaving,
        EcPowerMode::PowerSaving => EcPowerMode::Performance,
        EcPowerMode::Performance => EcPowerMode::Entertainment,
    };
    ec::set_power_mode(next)?;
    Ok(format!("power mode -> {:?}", next))
}

fn launch_display_switch() -> Result<String, String> {
    Command::new("displayswitch.exe")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .creation_flags(CREATE_NO_WINDOW)
        .spawn()
        .map(|_| "launched displayswitch.exe".to_string())
        .map_err(|e| format!("displayswitch.exe: {e}"))
}
