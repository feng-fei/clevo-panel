//! System tray icon and right-click quick menu for background operation.

use std::ffi::c_void;
use std::panic::AssertUnwindSafe;
use std::sync::atomic::{AtomicBool, AtomicI32, AtomicIsize, Ordering};
use std::sync::OnceLock;

use windows::core::{w, PCWSTR};
use windows::Win32::Foundation::{HINSTANCE, HWND, LPARAM, LRESULT, POINT, WPARAM};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::Shell::{
    Shell_NotifyIconW, NIF_ICON, NIF_MESSAGE, NIF_TIP, NIM_ADD, NIM_DELETE, NOTIFYICONDATAW,
};
use windows::Win32::UI::WindowsAndMessaging::{
    AppendMenuW, CreatePopupMenu, CreateWindowExW, DefWindowProcW, DestroyMenu, DestroyWindow,
    DispatchMessageW, FindWindowW, GetCursorPos, GetMessageW, LoadIconW, LoadImageW,
    PostMessageW, PostQuitMessage, RegisterClassW, SetForegroundWindow, ShowWindow,
    TrackPopupMenu, TranslateMessage, HICON, HMENU, IDI_APPLICATION, IMAGE_ICON,
    LR_LOADFROMFILE, MF_CHECKED, MF_GRAYED, MF_SEPARATOR, MF_STRING, MSG, SW_RESTORE,
    SW_SHOWNORMAL, TPM_BOTTOMALIGN, TPM_NONOTIFY, TPM_RETURNCMD, TPM_RIGHTBUTTON, WM_APP,
    WM_CLOSE, WM_CONTEXTMENU, WM_DESTROY, WM_LBUTTONDBLCLK, WM_NULL, WM_RBUTTONUP, WNDCLASSW,
    WS_OVERLAPPED, WINDOW_EX_STYLE,
};

const CALLBACK_MSG: u32 = WM_APP + 1;
const TRAY_UID: u32 = 1;
const CLASS_NAME: &str = "ClevoControlCenterTrayWindow";

static STARTED: AtomicBool = AtomicBool::new(false);
static POWER_CODE: AtomicI32 = AtomicI32::new(-1);
static FAN_CODE: AtomicI32 = AtomicI32::new(-1);
static EXIT_REQUESTED: AtomicBool = AtomicBool::new(false);
static TRAY_HWND: AtomicIsize = AtomicIsize::new(0);
static TRAY_ICON: AtomicIsize = AtomicIsize::new(0);

fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}


pub fn set_modes(power_code: Option<u8>, fan_code: Option<u8>) {
    if let Some(c) = power_code {
        POWER_CODE.store(c as i32, Ordering::Relaxed);
    }
    if let Some(c) = fan_code {
        FAN_CODE.store(c as i32, Ordering::Relaxed);
    }
}

pub fn exit_requested() -> bool {
    EXIT_REQUESTED.load(Ordering::SeqCst)
}

pub fn request_quit() {
    EXIT_REQUESTED.store(true, Ordering::SeqCst);
}

pub fn stop() {
    let raw = TRAY_HWND.load(Ordering::SeqCst);
    if raw != 0 {
        unsafe {
            let _ = PostMessageW(Some(HWND(raw as *mut c_void)), WM_CLOSE, WPARAM(0), LPARAM(0));
        }
    }
}

pub fn show_main_window() {
    unsafe {
        if let Ok(hwnd) = FindWindowW(PCWSTR::null(), w!("Clevo Control Center")) {
            if !hwnd.0.is_null() {
                let _ = ShowWindow(hwnd, SW_RESTORE);
                let _ = ShowWindow(hwnd, SW_SHOWNORMAL);
                let _ = SetForegroundWindow(hwnd);
            }
        }
    }
}

fn post_exit() {
    EXIT_REQUESTED.store(true, Ordering::SeqCst);
    unsafe {
        if let Ok(hwnd) = FindWindowW(PCWSTR::null(), w!("Clevo Control Center")) {
            if !hwnd.0.is_null() {
                let _ = PostMessageW(Some(hwnd), WM_CLOSE, WPARAM(0), LPARAM(0));
            }
        }
    }
}

fn append_item(menu: HMENU, flags: u32, id: usize, text: &str) {
    let w = wide(text);
    unsafe {
        let _ = AppendMenuW(menu, windows::Win32::UI::WindowsAndMessaging::MENU_ITEM_FLAGS(flags), id, PCWSTR(w.as_ptr()));
    }
}

fn handle_menu_command(cmd: u32) {
    match cmd {
        1 => {
            if crate::ec::set_power_mode(crate::types::EcPowerMode::Quiet).is_ok() {
                POWER_CODE.store(0, Ordering::Relaxed);
            }
        }
        2 => {
            if crate::ec::set_power_mode(crate::types::EcPowerMode::PowerSaving).is_ok() {
                POWER_CODE.store(1, Ordering::Relaxed);
            }
        }
        3 => {
            if crate::ec::set_power_mode(crate::types::EcPowerMode::Performance).is_ok() {
                POWER_CODE.store(2, Ordering::Relaxed);
            }
        }
        4 => {
            if crate::ec::set_power_mode(crate::types::EcPowerMode::Entertainment).is_ok() {
                POWER_CODE.store(3, Ordering::Relaxed);
            }
        }
        11 => {
            if crate::ec::set_fan_mode(crate::types::EcFanMode::Auto).is_ok() {
                FAN_CODE.store(0, Ordering::Relaxed);
            }
        }
        12 => {
            if crate::ec::set_fan_mode(crate::types::EcFanMode::Max).is_ok() {
                FAN_CODE.store(1, Ordering::Relaxed);
            }
        }
        13 => {
            if crate::ec::set_fan_mode(crate::types::EcFanMode::Silent).is_ok() {
                FAN_CODE.store(3, Ordering::Relaxed);
            }
        }
        14 => {
            if crate::ec::set_fan_mode(crate::types::EcFanMode::MaxQ).is_ok() {
                FAN_CODE.store(5, Ordering::Relaxed);
            }
        }
        100 => show_main_window(),
        101 => post_exit(),
        _ => {}
    }
}

fn show_popup_menu(hwnd: HWND) {
    unsafe {
        let Ok(menu) = CreatePopupMenu() else { return };
        let power = POWER_CODE.load(Ordering::Relaxed);
        let fan = FAN_CODE.load(Ordering::Relaxed);
        append_item(menu, (MF_STRING | MF_GRAYED).0, 0, "电源模式");
        for (id, label, code) in [
            (1usize, "安静", 0i32),
            (2, "省电", 1),
            (3, "性能", 2),
            (4, "娱乐", 3),
        ] {
            let mut flags = MF_STRING.0;
            if power == code {
                flags |= MF_CHECKED.0;
            }
            append_item(menu, flags, id, label);
        }
        append_item(menu, MF_SEPARATOR.0, 0, "");
        append_item(menu, (MF_STRING | MF_GRAYED).0, 0, "风扇模式");
        for (id, label, code) in [
            (11usize, "自动", 0i32),
            (12, "最大", 1),
            (13, "静音", 3),
            (14, "MAX-Q", 5),
        ] {
            let mut flags = MF_STRING.0;
            if fan == code {
                flags |= MF_CHECKED.0;
            }
            append_item(menu, flags, id, label);
        }
        if fan == 6 {
            append_item(menu, (MF_STRING | MF_CHECKED | MF_GRAYED).0, 0, "自定义曲线（运行中）");
        }
        append_item(menu, MF_SEPARATOR.0, 0, "");
        append_item(menu, MF_STRING.0, 100, "显示主窗口");
        append_item(menu, MF_STRING.0, 101, "退出");

        let mut pt = POINT::default();
        let _ = GetCursorPos(&mut pt);
        let _ = SetForegroundWindow(hwnd);
        let flags = TPM_RIGHTBUTTON | TPM_RETURNCMD | TPM_NONOTIFY | TPM_BOTTOMALIGN;
        let cmd = TrackPopupMenu(menu, flags, pt.x, pt.y, None, hwnd, None).0 as u32;
        let _ = DestroyMenu(menu);
        let _ = PostMessageW(Some(hwnd), WM_NULL, WPARAM(0), LPARAM(0));
        if cmd != 0 {
            handle_menu_command(cmd);
        }
    }
}

unsafe extern "system" fn wnd_proc(hwnd: HWND, msg: u32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    match msg {
        CALLBACK_MSG => {
            let event = (lparam.0 as u32) & 0xFFFF;
            match event {
                WM_RBUTTONUP | WM_CONTEXTMENU => show_popup_menu(hwnd),
                WM_LBUTTONDBLCLK => show_main_window(),
                _ => {}
            }
            LRESULT(0)
        }
        WM_CLOSE => {
            let _ = DestroyWindow(hwnd);
            LRESULT(0)
        }
        WM_DESTROY => {
            let raw = TRAY_HWND.swap(0, Ordering::SeqCst);
            let icon_raw = TRAY_ICON.swap(0, Ordering::SeqCst);
            if raw != 0 {
                let mut nid = NOTIFYICONDATAW::default();
                nid.cbSize = std::mem::size_of::<NOTIFYICONDATAW>() as u32;
                nid.hWnd = HWND(raw as *mut c_void);
                nid.uID = TRAY_UID;
                nid.hIcon = HICON(icon_raw as *mut c_void);
                let _ = Shell_NotifyIconW(NIM_DELETE, &nid);
            }
            PostQuitMessage(0);
            LRESULT(0)
        }
        _ => DefWindowProcW(hwnd, msg, wparam, lparam),
    }
}

fn load_tray_icon() -> HICON {
    let mut candidates: Vec<std::path::PathBuf> = Vec::new();
    if let Ok(exe) = std::env::current_exe() {
        if let Some(dir) = exe.parent() {
            candidates.push(dir.join("clevo.ico"));
            candidates.push(dir.join("assets").join("clevo.ico"));
        }
    }
    if let Ok(cwd) = std::env::current_dir() {
        candidates.push(cwd.join("assets").join("clevo.ico"));
    }
    for path in candidates {
        if !path.exists() {
            continue;
        }
        let wpath = wide(&path.to_string_lossy());
        unsafe {
            if let Ok(handle) = LoadImageW(
                None,
                PCWSTR(wpath.as_ptr()),
                IMAGE_ICON,
                32,
                32,
                LR_LOADFROMFILE,
            ) {
                if !handle.0.is_null() {
                    return HICON(handle.0);
                }
            }
        }
    }
    unsafe {
        LoadIconW(None, IDI_APPLICATION).unwrap_or(HICON(std::ptr::null_mut()))
    }
}

fn run_tray_thread() {
    unsafe {
        let module = match GetModuleHandleW(None) {
            Ok(m) => m,
            Err(_) => return,
        };
        let hinstance = HINSTANCE(module.0);
        let class_name = wide(CLASS_NAME);
        let wc = WNDCLASSW {
            lpfnWndProc: Some(wnd_proc),
            hInstance: hinstance,
            lpszClassName: PCWSTR(class_name.as_ptr()),
            ..Default::default()
        };
        let atom = RegisterClassW(&wc);
        if atom == 0 {
            return;
        }
        let title = wide("Clevo Control Center Tray");
        let hwnd = match CreateWindowExW(
            WINDOW_EX_STYLE(0),
            PCWSTR(class_name.as_ptr()),
            PCWSTR(title.as_ptr()),
            WS_OVERLAPPED,
            0,
            0,
            0,
            0,
            None,
            None,
            Some(hinstance),
            None,
        ) {
            Ok(h) => h,
            Err(_) => return,
        };
        TRAY_HWND.store(hwnd.0 as isize, Ordering::SeqCst);

        let icon = load_tray_icon();
        TRAY_ICON.store(icon.0 as isize, Ordering::SeqCst);
        let mut nid = NOTIFYICONDATAW::default();
        nid.cbSize = std::mem::size_of::<NOTIFYICONDATAW>() as u32;
        nid.hWnd = hwnd;
        nid.uID = TRAY_UID;
        nid.uFlags = NIF_MESSAGE | NIF_ICON | NIF_TIP;
        nid.uCallbackMessage = CALLBACK_MSG;
        nid.hIcon = icon;
        let tip = wide("Clevo Control Center - 右键快速切换电源/风扇");
        let n = tip.len().min(nid.szTip.len());
        nid.szTip[..n].copy_from_slice(&tip[..n]);
        let _ = Shell_NotifyIconW(NIM_ADD, &nid);

        let mut msg = MSG::default();
        while GetMessageW(&mut msg, None, 0, 0).0 > 0 {
            let _ = TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }
    }
}

pub fn start() {
    if STARTED.swap(true, Ordering::SeqCst) {
        return;
    }
    let result = std::panic::catch_unwind(AssertUnwindSafe(|| {
        let _ = std::thread::Builder::new()
            .name("clevo-tray".into())
            .spawn(run_tray_thread);
    }));
    if result.is_err() {
        STARTED.store(false, Ordering::SeqCst);
    }
}
