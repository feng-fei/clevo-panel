//! Disk inventory, SMART health/temperature and HDD idle-timeout control.
//!
//! * Disk list + SATA reliability counters come from the Windows Storage WMI
//!   provider (`ROOT\Microsoft\Windows\Storage`).
//! * NVMe SMART/Health log page (temperature, spare, percentage used, TBW,
//!   unsafe shutdowns, media errors) is read directly via
//!   `IOCTL_STORAGE_QUERY_PROPERTY / StorageDeviceProtocolSpecificProperty`.
//! * HDD idle timeout uses the active Windows power scheme `SUB_DISK/DISKIDLE`.

use std::ffi::c_void;
use std::sync::Mutex;
use std::time::{Duration, Instant};

use windows::core::{GUID, PCWSTR};
use windows::Win32::Foundation::{
    CloseHandle, LocalFree, GENERIC_READ, GENERIC_WRITE, HANDLE, HLOCAL,
};
use windows::Win32::Storage::FileSystem::{
    CreateFileW, FILE_ATTRIBUTE_NORMAL, FILE_SHARE_DELETE, FILE_SHARE_READ, FILE_SHARE_WRITE,
    OPEN_EXISTING,
};
use windows::Win32::System::IO::DeviceIoControl;
use windows::Win32::System::Ioctl::{
    NVMeDataTypeLogPage, PropertyStandardQuery, ProtocolTypeNvme,
    StorageDeviceProtocolSpecificProperty, IOCTL_STORAGE_QUERY_PROPERTY,
    STORAGE_PROTOCOL_SPECIFIC_DATA,
};
use windows::Win32::System::Power::{
    PowerGetActiveScheme, PowerReadACValueIndex, PowerReadDCValueIndex, PowerSetActiveScheme,
    PowerWriteACValueIndex, PowerWriteDCValueIndex,
};

use crate::ec;
use crate::types::DiskInfo;

const CACHE_TTL: Duration = Duration::from_secs(6);
const IOCTL_ATA_PASS_THROUGH: u32 = 0x0004_D02C;

// GUID_DISK_SUBGROUP {0012EE47-9041-4B5D-9B77-535FBA8B1442}
const GUID_DISK_SUBGROUP: GUID =
    GUID::from_u128(0x0012_ee47_9041_4b5d_9b77_535f_ba8b_1442);
// GUID_DISK_IDLE_TIMEOUT {6738E2C4-E8A5-4A42-B16A-E040E769756E}
const GUID_DISK_IDLE_TIMEOUT: GUID =
    GUID::from_u128(0x6738_e2c4_e8a5_4a42_b16a_e040_e769_756e);

static CACHE: Mutex<Option<(Instant, Vec<DiskInfo>)>> = Mutex::new(None);

fn lock_cache() -> std::sync::MutexGuard<'static, Option<(Instant, Vec<DiskInfo>)>> {
    CACHE.lock().unwrap_or_else(|e| e.into_inner())
}

/// Cached disk probe (~4 s TTL) so the 2 s UI worker does not hammer WMI.
pub fn probe() -> Vec<DiskInfo> {
    {
        let guard = lock_cache();
        if let Some((at, disks)) = guard.as_ref() {
            if at.elapsed() < CACHE_TTL {
                return disks.clone();
            }
        }
    }
    let disks = probe_uncached();
    *lock_cache() = Some((Instant::now(), disks.clone()));
    disks
}

fn bus_name(code: Option<u32>) -> String {
    match code {
        Some(3) | Some(11) => "SATA".into(),
        Some(17) => "NVMe".into(),
        Some(7) => "USB".into(),
        Some(10) => "SAS".into(),
        Some(8) => "RAID".into(),
        Some(14) => "Virtual".into(),
        Some(0) | None => "Unknown".into(),
        Some(other) => format!("Bus {other}"),
    }
}

fn media_name(code: Option<u32>) -> String {
    match code {
        Some(3) => "HDD".into(),
        Some(4) => "SSD".into(),
        Some(5) => "SCM".into(),
        _ => "Disk".into(),
    }
}

fn health_name(code: Option<u32>, text: Option<String>) -> String {
    if let Some(code) = code {
        return match code {
            0 => "健康".into(),
            1 => "警告".into(),
            2 => "异常".into(),
            _ => format!("状态 {code}"),
        };
    }
    match text.as_deref().map(str::trim) {
        Some("Healthy") | Some("0") => "健康".into(),
        Some("Warning") | Some("1") => "警告".into(),
        Some("Unhealthy") | Some("2") => "异常".into(),
        Some("Unknown") => "未知".into(),
        Some(other) if !other.is_empty() => other.to_string(),
        _ => "未知".into(),
    }
}

struct NvmeSmart {
    temperature_c: u16,
    critical_warning: u8,
    available_spare_pct: u8,
    percentage_used: u8,
    data_read_bytes: u64,
    data_written_bytes: u64,
    power_cycles: u64,
    power_on_hours: u64,
    unsafe_shutdowns: u64,
    media_errors: u64,
}

fn read_u64_le(data: &[u8], off: usize) -> u64 {
    let mut b = [0u8; 8];
    if let Some(s) = data.get(off..off + 8) {
        b.copy_from_slice(s);
    }
    u64::from_le_bytes(b)
}

fn nvme_smart(index: u32) -> Option<NvmeSmart> {
    let path = format!(r"\\.\PhysicalDrive{index}");
    let wide: Vec<u16> = path.encode_utf16().chain(std::iter::once(0)).collect();
    let handle = unsafe {
        CreateFileW(
            PCWSTR(wide.as_ptr()),
            GENERIC_READ.0 | GENERIC_WRITE.0,
            FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
            None,
            OPEN_EXISTING,
            FILE_ATTRIBUTE_NORMAL,
            None,
        )
    }
    .ok()?;

    let total = 8 + std::mem::size_of::<STORAGE_PROTOCOL_SPECIFIC_DATA>() + 512;
    let mut buf = vec![0u8; total];
    buf[0..4].copy_from_slice(&StorageDeviceProtocolSpecificProperty.0.to_le_bytes());
    buf[4..8].copy_from_slice(&PropertyStandardQuery.0.to_le_bytes());
    let psd = STORAGE_PROTOCOL_SPECIFIC_DATA {
        ProtocolType: ProtocolTypeNvme,
        DataType: NVMeDataTypeLogPage.0 as u32,
        ProtocolDataRequestValue: 0x02, // NVMe SMART / Health Information log
        ProtocolDataRequestSubValue: 0,
        ProtocolDataOffset: std::mem::size_of::<STORAGE_PROTOCOL_SPECIFIC_DATA>() as u32,
        ProtocolDataLength: 512,
        FixedProtocolReturnData: 0,
        ProtocolDataRequestSubValue2: 0,
        ProtocolDataRequestSubValue3: 0,
        ProtocolDataRequestSubValue4: 0,
    };
    let psd_size = std::mem::size_of::<STORAGE_PROTOCOL_SPECIFIC_DATA>();
    unsafe {
        std::ptr::copy_nonoverlapping(
            &psd as *const _ as *const u8,
            buf.as_mut_ptr().add(8),
            psd_size,
        );
    }

    let mut returned = 0u32;
    let ok = unsafe {
        DeviceIoControl(
            handle,
            IOCTL_STORAGE_QUERY_PROPERTY,
            Some(buf.as_ptr().cast()),
            buf.len() as u32,
            Some(buf.as_mut_ptr().cast()),
            buf.len() as u32,
            Some(&mut returned),
            None,
        )
    }
    .is_ok();
    if !ok || returned < 48 + 512 {
        unsafe {
            let _ = CloseHandle(handle);
        }
        return None;
    }
    // STORAGE_PROTOCOL_DATA_DESCRIPTOR: Version/Size (8 bytes) + protocol data
    // (40 bytes), then the 512-byte NVMe log page at offset 48.
    let data = &buf[48..48 + 512];
    let composite_k = u16::from_le_bytes([data[1], data[2]]);
    let temperature_c = composite_k.saturating_sub(273);
    let smart = NvmeSmart {
        temperature_c,
        critical_warning: data[0],
        available_spare_pct: data[3],
        percentage_used: data[5],
        data_read_bytes: read_u64_le(data, 32).saturating_mul(512_000),
        data_written_bytes: read_u64_le(data, 48).saturating_mul(512_000),
        power_cycles: read_u64_le(data, 112),
        power_on_hours: read_u64_le(data, 128),
        unsafe_shutdowns: read_u64_le(data, 144),
        media_errors: read_u64_le(data, 160),
    };
    unsafe {
        let _ = CloseHandle(handle);
    }
    Some(smart)
}

#[repr(C)]
struct AtaPassThrough {
    length: u16,
    ata_flags: u16,
    path_id: u8,
    target_id: u8,
    lun: u8,
    reserved_as_uchar: u8,
    data_transfer_length: u32,
    time_out_value: u32,
    reserved_as_ulong: u32,
    data_buffer_offset: usize,
    previous_task_file: [u8; 8],
    current_task_file: [u8; 8],
}
const _: () = assert!(std::mem::size_of::<AtaPassThrough>() == 48);

#[derive(Default)]
struct SataSmart {
    temperature_c: Option<u16>,
    power_on_hours: Option<u64>,
    start_stop_cycles: Option<u64>,
    load_unload_cycles: Option<u64>,
    media_errors: Option<u64>,
}

/// Reads SATA SMART READ DATA (ATA command 0xB0 / feature 0xD0) through
/// IOCTL_ATA_PASS_THROUGH.  The Intel RAID miniport rejects the _DIRECT
/// variant with ERROR_NOT_ENOUGH_MEMORY, so the buffered IOCTL is used.
fn sata_smart(index: u32) -> Option<SataSmart> {
    let path = format!(r"\\.\PhysicalDrive{index}");
    let wide: Vec<u16> = path.encode_utf16().chain(std::iter::once(0)).collect();
    let handle = unsafe {
        CreateFileW(
            PCWSTR(wide.as_ptr()),
            GENERIC_READ.0 | GENERIC_WRITE.0,
            FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
            None,
            OPEN_EXISTING,
            FILE_ATTRIBUTE_NORMAL,
            None,
        )
    }
    .ok()?;

    let data_offset = 64usize;
    let total = data_offset + 512;
    let mut buf = vec![0u8; total];
    let mut ata = AtaPassThrough {
        length: std::mem::size_of::<AtaPassThrough>() as u16,
        ata_flags: 0x02, // ATA_FLAGS_DATA_IN
        path_id: 0,
        target_id: 0,
        lun: 0,
        reserved_as_uchar: 0,
        data_transfer_length: 512,
        time_out_value: 10,
        reserved_as_ulong: 0,
        data_buffer_offset: data_offset,
        previous_task_file: [0; 8],
        current_task_file: [0; 8],
    };
    ata.current_task_file[0] = 0xD0; // SMART READ DATA
    ata.current_task_file[1] = 0x01;
    ata.current_task_file[3] = 0x4F;
    ata.current_task_file[4] = 0xC2;
    ata.current_task_file[6] = 0xB0; // ATA command SMART
    let ata_size = std::mem::size_of::<AtaPassThrough>();
    unsafe {
        std::ptr::copy_nonoverlapping(
            &ata as *const _ as *const u8,
            buf.as_mut_ptr(),
            ata_size,
        );
    }

    let mut returned = 0u32;
    let ok = unsafe {
        DeviceIoControl(
            handle,
            IOCTL_ATA_PASS_THROUGH,
            Some(buf.as_ptr().cast()),
            buf.len() as u32,
            Some(buf.as_mut_ptr().cast()),
            buf.len() as u32,
            Some(&mut returned),
            None,
        )
    }
    .is_ok();
    if !ok || returned < (data_offset + 362) as u32 {
        unsafe {
            let _ = CloseHandle(handle);
        }
        return None;
    }
    let data = &buf[data_offset..data_offset + 512];
    let mut smart = SataSmart::default();
    let mut temp_194: Option<u16> = None;
    let mut temp_190: Option<u16> = None;
    for i in 0..30usize {
        let off = 2 + i * 12;
        let id = data[off];
        if id == 0 {
            break;
        }
        let raw = &data[off + 5..off + 11];
        match id {
            4 => smart.start_stop_cycles = Some(u16::from_le_bytes([raw[0], raw[1]]) as u64),
            9 => smart.power_on_hours =
                Some(u32::from_le_bytes([raw[0], raw[1], raw[2], raw[3]]) as u64),
            193 => smart.load_unload_cycles =
                Some(u16::from_le_bytes([raw[0], raw[1]]) as u64),
            194 => temp_194 = Some(raw[0] as u16),
            190 => temp_190 = Some(raw[0] as u16),
            198 => smart.media_errors =
                Some(u16::from_le_bytes([raw[0], raw[1]]) as u64),
            _ => {}
        }
    }
    smart.temperature_c = temp_194.or(temp_190).filter(|&t| t > 0 && t <= 120);
    smart.power_on_hours = smart.power_on_hours.filter(|&h| h > 0);
    smart.start_stop_cycles = smart.start_stop_cycles.filter(|&v| v > 0);
    smart.load_unload_cycles = smart.load_unload_cycles.filter(|&v| v > 0);
    unsafe {
        let _ = CloseHandle(handle);
    }
    Some(smart)
}

fn probe_uncached() -> Vec<DiskInfo> {
    let physical = ec::storage_wmi_rows(
        "SELECT DeviceId, FriendlyName, MediaType, BusType, Size, HealthStatus, FirmwareVersion FROM MSFT_PhysicalDisk",
    );

    let mut disks: Vec<DiskInfo> = Vec::new();
    for row in &physical {
        let id_text = ec::storage_wmi_text(row, "DeviceId")
            .unwrap_or_default()
            .trim()
            .to_string();
        let index = id_text.parse::<u32>().unwrap_or(0);
        let bus_code = ec::storage_wmi_u32(row, "BusType");
        let media_code = ec::storage_wmi_u32(row, "MediaType");
        let bus = bus_name(bus_code);
        let media = media_name(media_code);
        let health = health_name(
            ec::storage_wmi_u32(row, "HealthStatus"),
            ec::storage_wmi_text(row, "HealthStatus"),
        );
        let name = ec::storage_wmi_text(row, "FriendlyName")
            .unwrap_or_else(|| format!("Disk {index}"))
            .trim()
            .to_string();

        let mut d = DiskInfo {
            index,
            name,
            bus: bus.clone(),
            media: media.clone(),
            size_bytes: ec::storage_wmi_u64(row, "Size").unwrap_or(0),
            firmware: ec::storage_wmi_text(row, "FirmwareVersion")
                .unwrap_or_default()
                .trim()
                .to_string(),
            health,
            ..DiskInfo::default()
        };

        if bus != "NVMe" {
            if let Some(smart) = sata_smart(index) {
                if let Some(t) = smart.temperature_c {
                    d.temperature_c = Some(t);
                }
                if smart.power_on_hours.is_some() {
                    d.power_on_hours = smart.power_on_hours;
                }
                if smart.start_stop_cycles.is_some() {
                    d.start_stop_cycles = smart.start_stop_cycles;
                }
                if smart.load_unload_cycles.is_some() {
                    d.load_unload_cycles = smart.load_unload_cycles;
                }
                if smart.media_errors.is_some() {
                    d.media_errors = smart.media_errors;
                }
            }
        }

        if bus == "NVMe" {
            if let Some(smart) = nvme_smart(index) {
                d.temperature_c = Some(smart.temperature_c);
                d.critical_warning = Some(smart.critical_warning);
                d.available_spare_pct = Some(smart.available_spare_pct);
                d.wear_pct = Some(smart.percentage_used as u16);
                if smart.power_on_hours > 0 {
                    d.power_on_hours = Some(smart.power_on_hours);
                }
                d.power_cycles = Some(smart.power_cycles);
                d.unsafe_shutdowns = Some(smart.unsafe_shutdowns);
                d.media_errors = Some(smart.media_errors);
                d.data_read_bytes = Some(smart.data_read_bytes);
                d.data_written_bytes = Some(smart.data_written_bytes);
            }
        }
        disks.push(d);
    }
    disks.sort_by_key(|d| d.index);
    disks
}

// --- HDD idle timeout (Windows power plan SUB_DISK / DISKIDLE) --------------

fn active_scheme() -> Result<GUID, String> {
    let mut ptr: *mut GUID = std::ptr::null_mut();
    let rc = unsafe { PowerGetActiveScheme(None, &mut ptr) };
    if rc.0 != 0 || ptr.is_null() {
        return Err(format!("读取当前电源计划失败（{}）", rc.0));
    }
    let guid = unsafe { *ptr };
    unsafe {
        let _ = LocalFree(Some(HLOCAL(ptr as *mut c_void)));
    }
    Ok(guid)
}

/// Returns (AC seconds, DC seconds) for "Turn off hard disk after".
pub fn idle_timeout() -> (Option<u32>, Option<u32>) {
    let Ok(guid) = active_scheme() else {
        return (None, None);
    };
    unsafe {
        let mut ac: u32 = 0;
        let mut dc: u32 = 0;
        let r1 = PowerReadACValueIndex(
            None,
            Some(&guid),
            Some(&GUID_DISK_SUBGROUP),
            Some(&GUID_DISK_IDLE_TIMEOUT),
            &mut ac,
        );
        let r2 = PowerReadDCValueIndex(
            None,
            Some(&guid),
            Some(&GUID_DISK_SUBGROUP),
            Some(&GUID_DISK_IDLE_TIMEOUT),
            &mut dc,
        );
        (
            (r1.0 == 0).then_some(ac),
            (r2 == 0).then_some(dc),
        )
    }
}

/// Sets both AC and DC "Turn off hard disk after" to the same timeout.
pub fn set_idle_timeout_seconds(seconds: u32) -> Result<(), String> {
    let guid = active_scheme()?;
    unsafe {
        let r1 = PowerWriteACValueIndex(
            None,
            &guid,
            Some(&GUID_DISK_SUBGROUP),
            Some(&GUID_DISK_IDLE_TIMEOUT),
            seconds,
        );
        let r2 = PowerWriteDCValueIndex(
            None,
            &guid,
            Some(&GUID_DISK_SUBGROUP),
            Some(&GUID_DISK_IDLE_TIMEOUT),
            seconds,
        );
        if r1.0 != 0 || r2 != 0 {
            return Err(format!(
                "写入硬盘空闲关闭时间失败（AC 错误 {}，DC 错误 {}）",
                r1.0, r2
            ));
        }
        let r3 = PowerSetActiveScheme(None, Some(&guid));
        if r3.0 != 0 {
            return Err(format!("应用电源计划失败（错误 {}）", r3.0));
        }
    }
    Ok(())
}
