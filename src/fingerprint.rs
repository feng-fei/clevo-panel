#![allow(dead_code)]
//! Read-only fingerprint / Windows Hello (WinBio) status for the Clevo T1000 panel.
//!
//! Findings behind this module (read-only; it never writes services, drivers or registry):
//! - Hardware: Synaptics WBDI Fingerprint Reader - USB 073 (USB\VID_06CB&PID_0078),
//!   driver package oem25.inf / synawudfbiousbclevoprod.inf (Synaptics 5.5.2707.1073,
//!   2018-03-08, WHQL signed, UMDF via WUDFRd + WinUsb), non-ESS "SynaBscAdapter" path.
//! - When WbioSrvc (Windows Biometric Service) is running, WinBioEnumBiometricUnits
//!   returns one fingerprint unit and WinBioOpenSession succeeds. A raw elevated capture
//!   request waits for a finger (sensor path works end-to-end).
//! - WbioSrvc is Automatic, yet may be left stopped; while stopped Settings shows
//!   fingerprint as unavailable. Starting it (admin: Start-Service WbioSrvc) is enough.
//! - No newer driver for PID_0078 exists in Windows Update Catalog: 5.5.2707.1073 is the
//!   final version (newer Synaptics 5.5.4xxx / 6.x packages target other PIDs).
//! - The sensor is non-ESS (no SecureFingerprint / no config 1). On Windows 11 24H2+
//!   Enhanced Sign-in Security must stay off for it to work; if ESS blocks non-ESS
//!   sensors (NonEssSensorsBlocked=1) Windows Hello will refuse the sensor.
//! - Enrollment is separate from the driver: WinBioGetEnrolledFactors(SID) reports 0
//!   until the user enrolls a finger in Settings > Accounts > Sign-in options.

use std::ffi::c_void;
use std::mem;
use std::ptr;
use std::os::windows::process::CommandExt;
use std::process::Command;

const CREATE_NO_WINDOW: u32 = 0x0800_0000;

type HKEY = *mut c_void;
type HANDLE = *mut c_void;

const HKEY_LOCAL_MACHINE: HKEY = (-2147483646isize) as HKEY; // 0x80000002 sign-extended
const KEY_READ: u32 = 0x20019;
const SC_MANAGER_CONNECT: u32 = 0x0001;
const SERVICE_QUERY_STATUS: u32 = 0x0004;
const SERVICE_RUNNING: u32 = 4;
const TOKEN_QUERY: u32 = 0x0008;
const TOKEN_USER_CLASS: u32 = 1;
const WINBIO_TYPE_FINGERPRINT: u32 = 8;
const WINBIO_ID_TYPE_SID: u32 = 3;
const DN_STARTED: u32 = 0x0000_0008;

const DEV_ENUM_PATH: &str = "SYSTEM\\CurrentControlSet\\Enum\\USB\\VID_06CB&PID_0078";
const BIO_CLASS_GUID: &str = "{53d29ef7-377c-4d14-864b-eb3a85769359}";
const WINBIO_KEY: &str = "SOFTWARE\\Microsoft\\Windows\\CurrentVersion\\WinBio";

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

/// WINBIO_UNIT_SCHEMA layout used by Windows 10/11 (inline WCHAR[256] strings).
#[repr(C)]
struct WinBioUnitSchema {
    unit_id: u32,
    pool_type: u32,
    biometric_factor: u32,
    sensor_sub_type: u32,
    capabilities: u32,
    device_instance_id: [u16; 256],
    description: [u16; 256],
    manufacturer: [u16; 256],
    model: [u16; 256],
    serial_number: [u16; 256],
    fw_major: u32,
    fw_minor: u32,
}

/// WINBIO_IDENTITY: Type (4 bytes) + union { ULONG Size; UCHAR Data[68]; }.
#[repr(C)]
struct WinBioIdentity {
    id_type: u32,
    size: u32,
    data: [u8; 68],
}

type WinBioEnumUnitsFn =
    unsafe extern "system" fn(u32, *mut *mut WinBioUnitSchema, *mut usize) -> i32;
type WinBioFreeFn = unsafe extern "system" fn(*mut c_void) -> i32;
type WinBioGetEnrolledFactorsFn = unsafe extern "system" fn(*const WinBioIdentity, *mut u32) -> i32;
type CmLocateDevNodeFn = unsafe extern "system" fn(*mut u32, *const u16, u32) -> u32;
type CmGetDevNodeStatusFn =
    unsafe extern "system" fn(*mut u32, *mut u32, u32, u32) -> u32;

#[link(name = "advapi32")]
extern "system" {
    fn RegOpenKeyExW(
        hkey: HKEY,
        sub_key: *const u16,
        options: u32,
        sam_desired: u32,
        result: *mut HKEY,
    ) -> i32;
    fn RegQueryValueExW(
        hkey: HKEY,
        value_name: *const u16,
        reserved: *mut u32,
        value_type: *mut u32,
        data: *mut u8,
        data_size: *mut u32,
    ) -> i32;
    fn RegCloseKey(hkey: HKEY) -> i32;
    fn RegEnumKeyExW(
        hkey: HKEY,
        index: u32,
        name: *mut u16,
        name_size: *mut u32,
        reserved: *mut u32,
        class: *mut u16,
        class_size: *mut u32,
        last_write: *mut c_void,
    ) -> i32;
    fn OpenSCManagerW(
        machine_name: *const u16,
        database_name: *const u16,
        desired_access: u32,
    ) -> *mut c_void;
    fn OpenServiceW(scm: *mut c_void, service_name: *const u16, desired_access: u32)
        -> *mut c_void;
    fn QueryServiceStatus(service: *mut c_void, status: *mut ServiceStatus) -> i32;
    fn CloseServiceHandle(handle: *mut c_void) -> i32;
    fn OpenProcessToken(process: HANDLE, desired_access: u32, token: *mut HANDLE) -> i32;
    fn GetTokenInformation(
        token: HANDLE,
        info_class: u32,
        buf: *mut c_void,
        len: u32,
        return_len: *mut u32,
    ) -> i32;
    fn GetLengthSid(sid: *mut c_void) -> u32;
}

#[link(name = "kernel32")]
extern "system" {
    fn GetCurrentProcess() -> HANDLE;
    fn CloseHandle(handle: HANDLE) -> i32;
    fn LoadLibraryW(name: *const u16) -> *mut c_void;
    fn GetProcAddress(module: *mut c_void, name: *const u8) -> *mut c_void;
    fn FreeLibrary(module: *mut c_void) -> i32;
}

/// Snapshot of fingerprint / Windows Hello status shown by the control center.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct FingerprintInfo {
    pub device_present: bool,
    pub device_name: Option<String>,
    pub driver_version: Option<String>,
    pub driver_date: Option<String>,
    pub service_running: bool,
    pub sensor_ready: Option<bool>,
    pub enrolled: Option<bool>,
    pub notes: Vec<String>,
}

struct RegKey(HKEY);

impl Drop for RegKey {
    fn drop(&mut self) {
        unsafe {
            RegCloseKey(self.0);
        }
    }
}

struct Module(*mut c_void);

impl Drop for Module {
    fn drop(&mut self) {
        unsafe {
            FreeLibrary(self.0);
        }
    }
}

struct WinBioApi {
    _module: Module,
    enum_units: WinBioEnumUnitsFn,
    free: WinBioFreeFn,
    get_enrolled: WinBioGetEnrolledFactorsFn,
}

fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

fn open_key(path: &str) -> Option<RegKey> {
    let w = wide(path);
    let mut h: HKEY = ptr::null_mut();
    let rc = unsafe { RegOpenKeyExW(HKEY_LOCAL_MACHINE, w.as_ptr(), 0, KEY_READ, &mut h) };
    if rc == 0 && !h.is_null() {
        Some(RegKey(h))
    } else {
        None
    }
}

fn reg_string(key: &RegKey, name: &str) -> Option<String> {
    let n = wide(name);
    let mut value_type: u32 = 0;
    let mut size: u32 = 0;
    let rc = unsafe {
        RegQueryValueExW(
            key.0,
            n.as_ptr(),
            ptr::null_mut(),
            &mut value_type,
            ptr::null_mut(),
            &mut size,
        )
    };
    if (rc != 0 && rc != 234) || size == 0 || size > 65536 {
        return None;
    }
    let mut buf: Vec<u16> = vec![0u16; (size as usize + 1) / 2 + 1];
    let mut got = size;
    let rc = unsafe {
        RegQueryValueExW(
            key.0,
            n.as_ptr(),
            ptr::null_mut(),
            &mut value_type,
            buf.as_mut_ptr() as *mut u8,
            &mut got,
        )
    };
    if rc != 0 {
        return None;
    }
    let mut len = (got as usize / 2).min(buf.len());
    while len > 0 && buf[len - 1] == 0 {
        len -= 1;
    }
    Some(String::from_utf16_lossy(&buf[..len]))
}

fn reg_dword(key: &RegKey, name: &str) -> Option<u32> {
    let n = wide(name);
    let mut value_type: u32 = 0;
    let mut value: u32 = 0;
    let mut size: u32 = mem::size_of::<u32>() as u32;
    let rc = unsafe {
        RegQueryValueExW(
            key.0,
            n.as_ptr(),
            ptr::null_mut(),
            &mut value_type,
            &mut value as *mut u32 as *mut u8,
            &mut size,
        )
    };
    if rc == 0 && size == 4 {
        Some(value)
    } else {
        None
    }
}

fn enum_subkeys(key: &RegKey) -> Vec<String> {
    let mut names = Vec::new();
    for index in 0..64u32 {
        let mut buf = [0u16; 256];
        let mut len = buf.len() as u32;
        let rc = unsafe {
            RegEnumKeyExW(
                key.0,
                index,
                buf.as_mut_ptr(),
                &mut len,
                ptr::null_mut(),
                ptr::null_mut(),
                ptr::null_mut(),
                ptr::null_mut(),
            )
        };
        if rc != 0 {
            break;
        }
        names.push(String::from_utf16_lossy(&buf[..len as usize]));
    }
    names
}

fn service_running(name: &str) -> Option<bool> {
    unsafe {
        let scm = OpenSCManagerW(ptr::null(), ptr::null(), SC_MANAGER_CONNECT);
        if scm.is_null() {
            return None;
        }
        let w = wide(name);
        let svc = OpenServiceW(scm, w.as_ptr(), SERVICE_QUERY_STATUS);
        let result = if svc.is_null() {
            None
        } else {
            let mut status: ServiceStatus = mem::zeroed();
            if QueryServiceStatus(svc, &mut status) != 0 {
                Some(status.current_state == SERVICE_RUNNING)
            } else {
                None
            }
        };
        if !svc.is_null() {
            CloseServiceHandle(svc);
        }
        CloseServiceHandle(scm);
        result
    }
}

/// Returns (started, problem_code) for a present devnode, or None if not present.
fn devnode_state(instance_id: &str) -> Option<(bool, u32)> {
    let module = unsafe { LoadLibraryW(wide("cfgmgr32.dll").as_ptr()) };
    if module.is_null() {
        return None;
    }
    let mod_guard = Module(module);
    unsafe {
        let locate_ptr = GetProcAddress(mod_guard.0, b"CM_Locate_DevNodeW\0".as_ptr());
        let status_ptr = GetProcAddress(mod_guard.0, b"CM_Get_DevNode_Status\0".as_ptr());
        if locate_ptr.is_null() || status_ptr.is_null() {
            return None;
        }
        let locate: CmLocateDevNodeFn = mem::transmute(locate_ptr);
        let get_status: CmGetDevNodeStatusFn = mem::transmute(status_ptr);
        let w = wide(instance_id);
        let mut devinst: u32 = 0;
        // CM_LOCATE_DEVNODE_NORMAL = 0 -> only present devices are located.
        if locate(&mut devinst, w.as_ptr(), 0) != 0 {
            return None;
        }
        let mut status: u32 = 0;
        let mut problem: u32 = 0;
        if get_status(&mut status, &mut problem, devinst, 0) != 0 {
            return Some((false, 0));
        }
        Some((status & DN_STARTED != 0, problem))
    }
}

fn current_user_sid() -> Option<Vec<u8>> {
    unsafe {
        let mut token: HANDLE = ptr::null_mut();
        if OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token) == 0 {
            return None;
        }
        let mut needed: u32 = 0;
        GetTokenInformation(
            token,
            TOKEN_USER_CLASS,
            ptr::null_mut(),
            0,
            &mut needed,
        );
        if needed == 0 {
            CloseHandle(token);
            return None;
        }
        let words = (needed as usize + 7) / 8;
        let mut buf: Vec<u64> = vec![0u64; words];
        let ok = GetTokenInformation(
            token,
            TOKEN_USER_CLASS,
            buf.as_mut_ptr() as *mut c_void,
            (words * 8) as u32,
            &mut needed,
        );
        CloseHandle(token);
        if ok == 0 {
            return None;
        }
        // TOKEN_USER.User.Sid is the first pointer-sized field.
        let sid_ptr = *(buf.as_ptr() as *const *mut c_void);
        if sid_ptr.is_null() {
            return None;
        }
        let sid_len = GetLengthSid(sid_ptr) as usize;
        if sid_len == 0 || sid_len > 68 {
            return None;
        }
        let mut sid = vec![0u8; sid_len];
        ptr::copy_nonoverlapping(sid_ptr as *const u8, sid.as_mut_ptr(), sid_len);
        Some(sid)
    }
}

fn load_winbio() -> Option<WinBioApi> {
    let module = unsafe { LoadLibraryW(wide("winbio.dll").as_ptr()) };
    if module.is_null() {
        return None;
    }
    let module = Module(module);
    unsafe {
        let enum_ptr = GetProcAddress(module.0, b"WinBioEnumBiometricUnits\0".as_ptr());
        let free_ptr = GetProcAddress(module.0, b"WinBioFree\0".as_ptr());
        let enrolled_ptr = GetProcAddress(module.0, b"WinBioGetEnrolledFactors\0".as_ptr());
        if enum_ptr.is_null() || free_ptr.is_null() || enrolled_ptr.is_null() {
            return None;
        }
        Some(WinBioApi {
            enum_units: mem::transmute(enum_ptr),
            free: mem::transmute(free_ptr),
            get_enrolled: mem::transmute(enrolled_ptr),
            _module: module,
        })
    }
}

fn wide_buf_to_string(buf: &[u16]) -> String {
    let len = buf.iter().position(|&c| c == 0).unwrap_or(buf.len());
    String::from_utf16_lossy(&buf[..len])
}

/// Enumerates fingerprint units via WinBio. Returns (found, description).
fn enum_fingerprint_units(api: &WinBioApi) -> (bool, Option<String>) {
    let mut units: *mut WinBioUnitSchema = ptr::null_mut();
    let mut count: usize = 0;
    let hr = unsafe { (api.enum_units)(WINBIO_TYPE_FINGERPRINT, &mut units, &mut count) };
    if hr < 0 || units.is_null() || count == 0 {
        return (false, None);
    }
    let mut found = false;
    let mut description = None;
    unsafe {
        for index in 0..count {
            let unit = &*units.add(index);
            if unit.biometric_factor == WINBIO_TYPE_FINGERPRINT {
                found = true;
                let desc = wide_buf_to_string(&unit.description);
                if !desc.is_empty() {
                    description = Some(desc);
                }
                break;
            }
        }
        (api.free)(units as *mut c_void);
    }
    (found, description)
}

fn enrolled_factors(api: &WinBioApi, sid: &[u8]) -> Option<u32> {
    if sid.is_empty() || sid.len() > 68 {
        return None;
    }
    let mut identity = WinBioIdentity {
        id_type: WINBIO_ID_TYPE_SID,
        size: sid.len() as u32,
        data: [0u8; 68],
    };
    identity.data[..sid.len()].copy_from_slice(sid);
    let mut factors: u32 = 0;
    let hr = unsafe { (api.get_enrolled)(&identity, &mut factors) };
    if hr >= 0 {
        Some(factors)
    } else {
        None
    }
}

fn normalize_driver_date(raw: &str) -> String {
    let parts: Vec<&str> = raw.split('-').collect();
    if parts.len() == 3 {
        if let (Ok(month), Ok(day), Ok(year)) = (
            parts[0].parse::<u32>(),
            parts[1].parse::<u32>(),
            parts[2].parse::<u32>(),
        ) {
            if (1..=12).contains(&month) && (1..=31).contains(&day) {
                return format!("{:04}-{:02}-{:02}", year, month, day);
            }
        }
    }
    raw.to_string()
}

fn parse_device_desc(desc: &str) -> String {
    desc.rsplit(';').next().unwrap_or(desc).trim().to_string()
}

/// Fresh read-only probe. WinBio enumeration is an RPC (~0.5-2 s); call off the UI thread.
pub fn probe() -> FingerprintInfo {
    let mut info = FingerprintInfo::default();
    let mut notes: Vec<String> = Vec::new();

    // --- PnP device + bound driver (registry/Enum + cfgmgr32 presence) ---
    let mut device_state: Option<(bool, u32)> = None;
    if let Some(enum_key) = open_key(DEV_ENUM_PATH) {
        for sub in enum_subkeys(&enum_key) {
            let instance_id = format!("USB\\VID_06CB&PID_0078\\{}", sub);
            if let Some(state) = devnode_state(&instance_id) {
                info.device_present = true;
                device_state = Some(state);
                if let Some(inst_key) = open_key(&format!("{}\\{}", DEV_ENUM_PATH, sub)) {
                    let mut desc_name: Option<String> = None;
                    if let Some(driver) = reg_string(&inst_key, "Driver") {
                        if let Some(class_key) =
                            open_key(&format!("SYSTEM\\CurrentControlSet\\Control\\Class\\{}", driver))
                        {
                            info.device_name = reg_string(&class_key, "DriverDesc");
                            info.driver_version = reg_string(&class_key, "DriverVersion");
                            info.driver_date = reg_string(&class_key, "DriverDate")
                                .map(|d| normalize_driver_date(&d));
                        }
                    }
                    if let Some(desc) = reg_string(&inst_key, "DeviceDesc") {
                        desc_name = Some(parse_device_desc(&desc));
                    }
                    if info.device_name.is_none() {
                        info.device_name = desc_name;
                    }
                }
                break;
            }
        }
    }

    if !info.device_present {
        notes.push("未检测到 Synaptics WBDI 指纹传感器 (USB\\VID_06CB&PID_0078)".to_string());
    } else if let Some((started, problem)) = device_state {
        if !started || problem != 0 {
            notes.push(format!(
                "指纹设备已枚举但未正常启动 (ProblemCode {}); 请在设备管理器检查驱动",
                problem
            ));
        }
    }

    // --- Windows Biometric Service ---
    let svc = service_running("WbioSrvc");
    info.service_running = svc.unwrap_or(false);
    if !info.service_running {
        notes.push(
            "Windows Biometric Service (WbioSrvc) 未运行，设置中的指纹选项会不可用；请以管理员执行 Start-Service WbioSrvc（无需重装驱动）"
                .to_string(),
        );
    }

    // --- WinBio unit + enrollment (only meaningful while the service is running) ---
    if info.service_running {
        if let Some(api) = load_winbio() {
            let (ready, unit_desc) = enum_fingerprint_units(&api);
            info.sensor_ready = Some(ready);
            if let Some(desc) = unit_desc {
                info.device_name = Some(desc);
            }
            if ready {
                if let Some(sid) = current_user_sid() {
                    info.enrolled = enrolled_factors(&api, &sid).map(|f| f & WINBIO_TYPE_FINGERPRINT != 0);
                }
            }
        } else {
            notes.push("无法加载 winbio.dll，未能查询 WinBio 状态".to_string());
        }
    }

    // --- Non-ESS / ESS state (read-only registry values) ---
    let winbio_key = open_key(WINBIO_KEY);
    let ess_capable = winbio_key.as_ref().and_then(|k| reg_dword(k, "ESSCapableOnLastStart"));
    let non_ess_blocked = winbio_key.as_ref().and_then(|k| reg_dword(k, "NonEssSensorsBlocked"));

    if info.service_running {
        match info.sensor_ready {
            Some(true) => match info.enrolled {
                Some(false) => notes.push(
                    "驱动与传感器正常，但当前用户尚未录入指纹；打开 设置 > 账户 > 登录选项 > 指纹识别 (Windows Hello) 录入即可"
                        .to_string(),
                ),
                Some(true) => notes.push(
                    "已录入指纹；若登录仍不可用，请检查 WbioSrvc 是否运行以及 ESS 是否阻止了非 ESS 设备"
                        .to_string(),
                ),
                None => {}
            },
            Some(false) => notes.push(
                "WbioSrvc 正在运行但 WinBio 未枚举到指纹单元；可在设备管理器禁用/启用设备或重启 WbioSrvc 后再试"
                    .to_string(),
            ),
            None => {}
        }
    }

    if let Some(version) = info.driver_version.as_deref() {
        if version.starts_with("5.5.2707.") {
            notes.push(
                "5.5.2707.1073 是该传感器 (PID_0078) 在 Windows 更新目录中的最新官方驱动；Synaptics 5.5.4xxx/6.x 仅支持其他 PID，不能用于本机"
                    .to_string(),
            );
        }
    }
    if non_ess_blocked == Some(1) {
        notes.push(
            "ESS 当前阻止非 ESS 指纹设备 (NonEssSensorsBlocked=1)；请在 设置 > 账户 > 登录选项 > 其他设置 中关闭 增强的登录安全性"
                .to_string(),
        );
    } else if ess_capable == Some(0) {
        notes.push(
            "该传感器为非 ESS (经典 WinBio 路径，无 SecureFingerprint)；Windows 11 24H2+ 需保持 增强的登录安全性 关闭，否则 Windows Hello 会拒绝该指纹设备"
                .to_string(),
        );
    }

    info.notes = notes;
    info
}

/// Alias used by the UI refresh button; performs a fresh read-only probe.
pub fn refresh() -> FingerprintInfo {
    probe()
}

/// Opens Windows Settings -> Accounts -> Sign-in options (fingerprint enrollment / ESS).
pub fn open_sign_in_options() -> Result<(), String> {
    match Command::new("explorer.exe")
        .arg("ms-settings:signinoptions")
        .spawn()
    {
        Ok(_) => Ok(()),
        Err(first) => Command::new("cmd")
            .args(["/C", "start", "", "ms-settings:signinoptions"])
            .spawn()
            .map(|_| ())
            .map_err(|e| format!("无法打开 Windows 登录选项: {} / {}", first, e)),
    }
}

/// Start the Windows Biometric Service (requires elevation). Safe to call if already running.
pub fn start_service() -> Result<(), String> {
    if service_running("WbioSrvc") == Some(true) {
        return Ok(());
    }
    let out = Command::new("sc.exe")
        .args(["start", "WbioSrvc"])
        .creation_flags(CREATE_NO_WINDOW)
        .output()
        .map_err(|e| format!("无法调用 sc.exe 启动 WbioSrvc：{e}"))?;
    for _ in 0..20 {
        std::thread::sleep(std::time::Duration::from_millis(150));
        if service_running("WbioSrvc") == Some(true) {
            return Ok(());
        }
    }
    let detail = String::from_utf8_lossy(&out.stdout).trim().to_string();
    let err = String::from_utf8_lossy(&out.stderr).trim().to_string();
    Err(format!(
        "启动 Windows Biometric Service 失败（退出码 {}）：{} {}",
        out.status.code().unwrap_or(-1),
        detail,
        err
    ))
}
