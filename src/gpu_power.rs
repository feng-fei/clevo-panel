//! GPU TDP override via the NVIDIA Windows driver's VBIOS registry override.
//!
//! Verified on Terrans Force T1000 / GTX 1070 Max-Q (10DE:1BA1) with driver 582.78:
//! writing a modified VBIOS image (legacy image chain, TDP fields edited, 32-bit
//! checksum preserved) to the display adapter driver key value "vbios" makes the
//! driver load it on the next Windows start. The SPI/EEPROM is never touched and
//! the official signed 90W ROM remains the fallback.
//!
//! Base ROM: assets/205176_125w_86.04.67.00.18.rom (MSI GTX 1070 Mobile, 125W).
//! TDP is stored as two little-endian u32 milliwatt values right after the
//! 10-byte pattern 00 00 00 00 01 00 E8 03 00 00; the 32-bit image checksum
//! (sum of all bytes) is kept equal to the original by adjusting the 70 bytes
//! after the "PLEASE" signature, mirroring Mobile Pascal TDP Tweaker.

use std::ffi::c_void;
use std::ptr;

type Hkey = *mut c_void;

const HKEY_LOCAL_MACHINE: Hkey = (-2147483646isize) as Hkey;
const KEY_READ: u32 = 0x20019;
const KEY_SET_VALUE: u32 = 0x0002;
const KEY_WOW64_64KEY: u32 = 0x0100;
const REG_BINARY: u32 = 3;
const REG_SZ: u32 = 1;
const ERROR_SUCCESS: i32 = 0;
const ERROR_FILE_NOT_FOUND: i32 = 2;
const ERROR_NO_MORE_ITEMS: i32 = 259;

const CLASS_KEY: &str = r"SYSTEM\CurrentControlSet\Control\Class\{4d36e968-e325-11ce-bfc1-08002be10318}";
const MATCH_ID: &str = "ven_10de&dev_1ba1";
const VBIOS_VALUE: &str = "vbios";
const BACKUP_VALUE: &str = "VixLoaderPreviousEnableGpuFirmware";

#[link(name = "advapi32")]
extern "system" {
    fn RegOpenKeyExW(
        hkey: Hkey,
        sub_key: *const u16,
        options: u32,
        sam_desired: u32,
        result: *mut Hkey,
    ) -> i32;
    fn RegEnumKeyExW(
        hkey: Hkey,
        index: u32,
        name: *mut u16,
        name_size: *mut u32,
        reserved: *mut u32,
        class: *mut u16,
        class_size: *mut u32,
        last_write: *mut c_void,
    ) -> i32;
    fn RegQueryValueExW(
        hkey: Hkey,
        value_name: *const u16,
        reserved: *mut u32,
        value_type: *mut u32,
        data: *mut u8,
        data_size: *mut u32,
    ) -> i32;
    fn RegSetValueExW(
        hkey: Hkey,
        value_name: *const u16,
        reserved: u32,
        value_type: u32,
        data: *const u8,
        data_size: u32,
    ) -> i32;
    fn RegDeleteValueW(hkey: Hkey, value_name: *const u16) -> i32;
    fn RegFlushKey(hkey: Hkey) -> i32;
    fn RegCloseKey(hkey: Hkey) -> i32;
}

const TDP_PATTERN: [u8; 10] = [0x00, 0x00, 0x00, 0x00, 0x01, 0x00, 0xE8, 0x03, 0x00, 0x00];
const BASE_ROM: &[u8] = include_bytes!("../assets/205176_125w_86.04.67.00.18.rom");

pub const WATTS: [u32; 14] = [60, 65, 70, 75, 80, 85, 90, 95, 100, 105, 110, 115, 120, 125];

#[derive(Debug, Clone, Default, PartialEq)]
pub struct GpuPowerInfo {
    pub supported: bool,
    pub key_name: Option<String>,
    pub override_active: bool,
    pub override_watts: Option<u32>,
    pub override_len: Option<usize>,
    pub notes: Vec<String>,
}

fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

fn utf16_to_string(buf: &[u16]) -> String {
    let end = buf.iter().position(|&c| c == 0).unwrap_or(buf.len());
    String::from_utf16_lossy(&buf[..end])
}

fn open_key(subkey: &str, access: u32) -> Result<Hkey, i32> {
    let w = wide(subkey);
    let mut h: Hkey = ptr::null_mut();
    let rc = unsafe {
        RegOpenKeyExW(
            HKEY_LOCAL_MACHINE,
            w.as_ptr(),
            0,
            access | KEY_WOW64_64KEY,
            &mut h,
        )
    };
    if rc == ERROR_SUCCESS {
        Ok(h)
    } else {
        Err(rc)
    }
}

fn close_key(h: Hkey) {
    if !h.is_null() {
        unsafe {
            let _ = RegCloseKey(h);
        }
    }
}

fn enum_subkeys(h: Hkey) -> Vec<String> {
    let mut out = Vec::new();
    let mut index = 0u32;
    loop {
        let mut name = [0u16; 256];
        let mut size = name.len() as u32;
        let rc = unsafe {
            RegEnumKeyExW(
                h,
                index,
                name.as_mut_ptr(),
                &mut size,
                ptr::null_mut(),
                ptr::null_mut(),
                ptr::null_mut(),
                ptr::null_mut(),
            )
        };
        if rc == ERROR_NO_MORE_ITEMS || rc != ERROR_SUCCESS {
            break;
        }
        out.push(utf16_to_string(&name[..size as usize]));
        index += 1;
    }
    out
}

fn query_value(subkey: &str, name: &str) -> Result<Option<(u32, Vec<u8>)>, i32> {
    let h = open_key(subkey, KEY_READ)?;
    let nw = wide(name);
    let mut ty = 0u32;
    let mut size = 0u32;
    let rc = unsafe {
        RegQueryValueExW(
            h,
            nw.as_ptr(),
            ptr::null_mut(),
            &mut ty,
            ptr::null_mut(),
            &mut size,
        )
    };
    if rc == ERROR_FILE_NOT_FOUND {
        close_key(h);
        return Ok(None);
    }
    if rc != ERROR_SUCCESS {
        close_key(h);
        return Err(rc);
    }
    let mut data = vec![0u8; size as usize];
    let rc = unsafe {
        RegQueryValueExW(
            h,
            nw.as_ptr(),
            ptr::null_mut(),
            &mut ty,
            data.as_mut_ptr(),
            &mut size,
        )
    };
    close_key(h);
    if rc != ERROR_SUCCESS {
        return Err(rc);
    }
    data.truncate(size as usize);
    Ok(Some((ty, data)))
}

fn query_string(subkey: &str, name: &str) -> Option<String> {
    let (ty, data) = query_value(subkey, name).ok()??;
    if ty != REG_SZ {
        return None;
    }
    let mut units = Vec::with_capacity(data.len() / 2);
    for chunk in data.chunks_exact(2) {
        units.push(u16::from_le_bytes([chunk[0], chunk[1]]));
    }
    Some(utf16_to_string(&units))
}

fn detect_driver_key() -> Result<String, String> {
    let class = open_key(CLASS_KEY, KEY_READ)
        .map_err(|rc| format!("无法打开显卡类注册表键（错误 {rc}）"))?;
    let subs = enum_subkeys(class);
    close_key(class);
    for sub in subs {
        let path = format!("{CLASS_KEY}\\{sub}");
        if let Ok(h) = open_key(&path, KEY_READ) {
            close_key(h);
        } else {
            continue;
        }
        let full = format!("{CLASS_KEY}\\{sub}");
        if let Some(id) = query_string(&full, "MatchingDeviceId") {
            if id.to_lowercase().contains(MATCH_ID) {
                return Ok(sub);
            }
        }
    }
    Err("未找到 GTX 1070 Max-Q (10DE:1BA1) 的驱动注册表键".into())
}

fn full_key(sub: &str) -> String {
    format!("{CLASS_KEY}\\{sub}")
}

fn write_reg_binary(sub: &str, name: &str, data: &[u8]) -> Result<(), String> {
    let h = open_key(&full_key(sub), KEY_SET_VALUE)
        .map_err(|rc| format!("打开驱动键失败（错误 {rc}，需要管理员权限）"))?;
    let nw = wide(name);
    let rc = unsafe {
        RegSetValueExW(
            h,
            nw.as_ptr(),
            0,
            REG_BINARY,
            data.as_ptr(),
            data.len() as u32,
        )
    };
    if rc == ERROR_SUCCESS {
        unsafe {
            let _ = RegFlushKey(h);
        }
    }
    close_key(h);
    if rc == ERROR_SUCCESS {
        Ok(())
    } else {
        Err(format!("写入注册表值 {name} 失败（错误 {rc}）"))
    }
}

fn delete_reg_value(sub: &str, name: &str) -> Result<(), String> {
    let h = open_key(&full_key(sub), KEY_SET_VALUE)
        .map_err(|rc| format!("打开驱动键失败（错误 {rc}，需要管理员权限）"))?;
    let nw = wide(name);
    let rc = unsafe { RegDeleteValueW(h, nw.as_ptr()) };
    if rc == ERROR_SUCCESS || rc == ERROR_FILE_NOT_FOUND {
        unsafe {
            let _ = RegFlushKey(h);
        }
        close_key(h);
        Ok(())
    } else {
        close_key(h);
        Err(format!("删除注册表值 {name} 失败（错误 {rc}）"))
    }
}

fn find_pattern(data: &[u8], pat: &[u8]) -> Option<usize> {
    if pat.is_empty() || data.len() < pat.len() {
        return None;
    }
    data.windows(pat.len()).position(|w| w == pat)
}

fn build_rom(watts: u32) -> Result<Vec<u8>, String> {
    if !WATTS.contains(&watts) {
        return Err(format!("不支持的 TDP 档位：{watts}W"));
    }
    let mut data = BASE_ROM.to_vec();
    let pos = find_pattern(&data, &TDP_PATTERN).ok_or("内置 ROM 中未找到 TDP 表")?;
    if pos + 18 > data.len() {
        return Err("内置 ROM TDP 表偏移异常".into());
    }
    let old_sum = data
        .iter()
        .fold(0u32, |acc, &b| acc.wrapping_add(b as u32));
    let target = watts * 1000;
    data[pos + 10..pos + 14].copy_from_slice(&target.to_le_bytes());
    data[pos + 14..pos + 18].copy_from_slice(&target.to_le_bytes());
    let new_sum = data
        .iter()
        .fold(0u32, |acc, &b| acc.wrapping_add(b as u32));
    let offset = new_sum as i64 - old_sum as i64;
    if offset != 0 {
        let please = find_pattern(&data, b"PLEASE").ok_or("内置 ROM 中未找到 PLEASE 校验区")?;
        let start = please + 6;
        let end = (start + 70).min(data.len());
        let mut rest = offset;
        for byte in &mut data[start..end] {
            let cur = *byte as i64;
            if rest >= cur {
                rest -= cur;
                *byte = 0;
            } else if rest > 0 && rest < cur {
                *byte = (cur - rest) as u8;
                rest = 0;
            } else if rest < 0 {
                let spare = 255 - cur;
                if -rest >= spare {
                    rest += spare;
                    *byte = 255;
                } else {
                    *byte = (cur + (-rest)) as u8;
                    rest = 0;
                }
            }
            if rest == 0 {
                break;
            }
        }
        if rest != 0 {
            return Err("ROM 校验和修正失败".into());
        }
    }
    let final_sum = data
        .iter()
        .fold(0u32, |acc, &b| acc.wrapping_add(b as u32));
    if final_sum != old_sum {
        return Err("ROM 校验和校验失败".into());
    }
    Ok(data)
}

fn rom_watts(data: &[u8]) -> Option<u32> {
    let pos = find_pattern(data, &TDP_PATTERN)?;
    if pos + 18 > data.len() {
        return None;
    }
    let base = u32::from_le_bytes(data[pos + 10..pos + 14].try_into().ok()?);
    let max = u32::from_le_bytes(data[pos + 14..pos + 18].try_into().ok()?);
    if base != max || base % 1000 != 0 {
        return None;
    }
    let w = base / 1000;
    if (1..=1000).contains(&w) {
        Some(w)
    } else {
        None
    }
}

pub fn probe() -> GpuPowerInfo {
    let mut info = GpuPowerInfo::default();
    match detect_driver_key() {
        Ok(sub) => {
            info.supported = true;
            info.key_name = Some(sub.clone());
            match query_value(&full_key(&sub), VBIOS_VALUE) {
                Ok(Some((ty, data))) => {
                    if ty == REG_BINARY {
                        info.override_active = true;
                        info.override_len = Some(data.len());
                        info.override_watts = rom_watts(&data);
                        if info.override_watts.is_none() {
                            info.notes.push("驱动键中存在 vbios 覆盖，但不是本工具生成的 TDP 档位 ROM".into());
                        }
                    } else {
                        info.notes.push("驱动键中的 vbios 值不是 REG_BINARY".into());
                    }
                }
                Ok(None) => {}
                Err(rc) => info.notes.push(format!("读取 vbios 注册表值失败（错误 {rc}）")),
            }
            if info.override_active {
                info.notes.push("覆盖通过 Windows 驱动注册表在启动时加载，不写入 EEPROM；官方 90W ROM 保留为兜底".into());
            } else {
                info.notes.push("当前未启用覆盖，使用 EEPROM 中官方签名 90W ROM".into());
            }
        }
        Err(e) => {
            info.supported = false;
            info.notes.push(e);
        }
    }
    info
}

pub fn apply(watts: u32) -> Result<(), String> {
    let sub = detect_driver_key()?;
    let rom = build_rom(watts)?;
    write_reg_binary(&sub, VBIOS_VALUE, &rom)?;
    Ok(())
}

pub fn remove() -> Result<(), String> {
    let sub = detect_driver_key()?;
    delete_reg_value(&sub, VBIOS_VALUE)?;
    let _ = delete_reg_value(&sub, BACKUP_VALUE);
    Ok(())
}

fn find_gpu_instance_id() -> Result<String, String> {
    let pci_path = "SYSTEM\\CurrentControlSet\\Enum\\PCI";
    let h = open_key(pci_path, KEY_READ)
        .map_err(|rc| format!("无法打开 PCI 设备枚举键（错误 {rc}）"))?;
    let hwids = enum_subkeys(h);
    close_key(h);
    for hwid in hwids {
        if hwid.to_lowercase().contains(MATCH_ID) {
            let path = format!("{pci_path}\\{hwid}");
            let hh = open_key(&path, KEY_READ)
                .map_err(|rc| format!("打开 {hwid} 失败（错误 {rc}）"))?;
            let insts = enum_subkeys(hh);
            close_key(hh);
            if let Some(inst) = insts.into_iter().next() {
                return Ok(format!("PCI\\{hwid}\\{inst}"));
            }
        }
    }
    Err("未找到 GTX 1070 Max-Q 的 PnP 设备实例".into())
}

#[link(name = "kernel32")]
extern "system" {
    fn LoadLibraryW(name: *const u16) -> *mut c_void;
    fn GetProcAddress(module: *mut c_void, name: *const u8) -> *mut c_void;
}

/// Restart the discrete GPU device node (Disable + Enable).
/// Fixes the Pascal Optimus post-boot / post-sleep stuck-P0 idle state (~32 W, memory 4006 MHz).
pub fn reset_gpu_device() -> Result<(), String> {
    let instance = find_gpu_instance_id()?;
    unsafe {
        let module = LoadLibraryW(wide("cfgmgr32.dll").as_ptr());
        if module.is_null() {
            return Err("无法加载 cfgmgr32.dll".into());
        }
        let locate_ptr = GetProcAddress(module, b"CM_Locate_DevNodeW\0".as_ptr());
        let disable_ptr = GetProcAddress(module, b"CM_Disable_DevNode\0".as_ptr());
        let enable_ptr = GetProcAddress(module, b"CM_Enable_DevNode\0".as_ptr());
        if locate_ptr.is_null() || disable_ptr.is_null() || enable_ptr.is_null() {
            return Err("cfgmgr32 接口不完整".into());
        }
        let locate: unsafe extern "system" fn(*mut u32, *const u16, u32) -> u32 =
            std::mem::transmute(locate_ptr);
        let disable: unsafe extern "system" fn(u32, u32) -> u32 = std::mem::transmute(disable_ptr);
        let enable: unsafe extern "system" fn(u32, u32) -> u32 = std::mem::transmute(enable_ptr);

        let w = wide(&instance);
        let mut devinst: u32 = 0;
        // CM_LOCATE_DEVNODE_NORMAL = 0 (present devices only)
        let rc = locate(&mut devinst, w.as_ptr(), 0);
        if rc != 0 {
            return Err(format!("定位 GPU 设备失败（CR={rc}）"));
        }
        let rc = disable(devinst, 0);
        if rc != 0 {
            return Err(format!("禁用 GPU 设备失败（CR={rc}，需要管理员权限）"));
        }
        std::thread::sleep(std::time::Duration::from_millis(800));
        let rc = enable(devinst, 0);
        if rc != 0 {
            return Err(format!("重新启用 GPU 设备失败（CR={rc}）"));
        }
        std::thread::sleep(std::time::Duration::from_millis(1600));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rom_roundtrip_watts() {
        let base = BASE_ROM.to_vec();
        assert_eq!(rom_watts(&base), Some(125));
        for w in WATTS {
            let rom = build_rom(w).unwrap();
            assert_eq!(rom.len(), BASE_ROM.len());
            assert_eq!(rom_watts(&rom), Some(w));
            let sum_old: u32 = BASE_ROM.iter().map(|&b| b as u32).sum();
            let sum_new: u32 = rom.iter().map(|&b| b as u32).sum();
            assert_eq!(sum_old, sum_new);
        }
    }
}
