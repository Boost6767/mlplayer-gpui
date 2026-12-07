//! Windows 系统托盘实现。
//!
//! 采用「隐藏消息窗口 + Shell_NotifyIconW」的经典方案：
//!   - 后台线程创建 HWND_MESSAGE 专门接收托盘消息
//!   - 托盘事件（右键菜单、双击）在托盘线程里直接处理
//!   - 主窗口句柄通过全局 AtomicIsize 注入，托盘线程随时可用
//!   - 托盘菜单项通过 PostMessageW 与主窗口通信

#[cfg(target_os = "windows")]
mod imp {
    use std::os::windows::ffi::OsStrExt;
    use std::path::PathBuf;
    use std::ptr;
    use std::sync::atomic::{AtomicBool, AtomicIsize, Ordering};
    use std::sync::Mutex;
    use std::thread;
    use std::time::Duration;

    use windows_sys::core::{GUID, PCWSTR};
    use windows_sys::Win32::Foundation::*;
    use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
    use windows_sys::Win32::UI::Shell::*;
    use windows_sys::Win32::UI::WindowsAndMessaging::*;

    pub const WM_TRAY: u32 = WM_USER + 100;
    pub const IDM_SHOW: u32 = 2001;
    pub const IDM_PLAYPAUSE: u32 = 2002;
    pub const IDM_PREV: u32 = 2003;
    pub const IDM_NEXT: u32 = 2004;
    pub const IDM_EXIT: u32 = 2005;

    const TRAY_ICON_ID: u32 = 1;

    static MAIN_HWND: AtomicIsize = AtomicIsize::new(0);
    static TRAY_HWND: AtomicIsize = AtomicIsize::new(0);
    static EXIT_REQUESTED: AtomicBool = AtomicBool::new(false);
    static TRAY_HANDLE: Mutex<Option<TrayHandle>> = Mutex::new(None);

    pub struct TrayHandle {
        thread: Option<thread::JoinHandle<()>>,
    }

    unsafe impl Send for TrayHandle {}

    pub fn set_main_hwnd(hwnd: isize) {
        MAIN_HWND.store(hwnd, Ordering::Relaxed);
    }

    pub fn get_main_hwnd() -> HWND {
        MAIN_HWND.load(Ordering::Relaxed) as HWND
    }

    fn wide(s: &str) -> Vec<u16> {
        s.encode_utf16().chain(std::iter::once(0)).collect()
    }

    fn loword(v: u32) -> u32 {
        v & 0xFFFF
    }

    fn load_our_icon() -> HICON {
        let icon_path = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("assets")
            .join("icon.ico");
        let wide_path: Vec<u16> = icon_path
            .as_os_str()
            .encode_wide()
            .chain(std::iter::once(0))
            .collect();
        unsafe {
            let h = LoadImageW(
                ptr::null_mut(),
                wide_path.as_ptr(),
                IMAGE_ICON,
                0,
                0,
                LR_LOADFROMFILE | LR_DEFAULTSIZE,
            );
            if !h.is_null() {
                return h as HICON;
            }
            LoadIconW(ptr::null_mut(), IDI_APPLICATION as PCWSTR) as HICON
        }
    }

    unsafe extern "system" fn tray_wndproc(
        hwnd: HWND,
        msg: u32,
        wparam: WPARAM,
        lparam: LPARAM,
    ) -> LRESULT {
        match msg {
            WM_TRAY => {
                let event = loword(lparam as u32);
                match event {
                    WM_RBUTTONUP => show_tray_menu(hwnd),
                    WM_LBUTTONDBLCLK => toggle_main_window(),
                    _ => {}
                }
                0
            }
            WM_COMMAND => {
                let id = loword(wparam as u32);
                handle_menu_command(id);
                0
            }
            WM_CLOSE => {
                PostQuitMessage(0);
                0
            }
            _ => DefWindowProcW(hwnd, msg, wparam, lparam),
        }
    }

    fn register_class() -> u16 {
        let class_name = wide("MLPlayerTrayWnd");
        let wc = WNDCLASSW {
            style: CS_DBLCLKS,
            lpfnWndProc: Some(tray_wndproc),
            cbClsExtra: 0,
            cbWndExtra: 0,
            hInstance: unsafe { GetModuleHandleW(ptr::null()) },
            hIcon: ptr::null_mut(),
            hCursor: ptr::null_mut(),
            hbrBackground: ptr::null_mut(),
            lpszMenuName: ptr::null(),
            lpszClassName: class_name.as_ptr(),
        };
        unsafe { RegisterClassW(&wc) }
    }

    fn create_message_window() -> HWND {
        let class_name = wide("MLPlayerTrayWnd");
        unsafe {
            CreateWindowExW(
                0,
                class_name.as_ptr(),
                class_name.as_ptr(),
                0,
                0,
                0,
                0,
                0,
                HWND_MESSAGE,
                ptr::null_mut(),
                GetModuleHandleW(ptr::null()),
                ptr::null_mut(),
            )
        }
    }

    fn build_nid(hwnd: HWND, tooltip: Option<&str>, icon: HICON, flags: NOTIFY_ICON_DATA_FLAGS) -> NOTIFYICONDATAW {
        let tip = tooltip.map(wide).unwrap_or_default();
        let mut nid = NOTIFYICONDATAW {
            cbSize: std::mem::size_of::<NOTIFYICONDATAW>() as u32,
            hWnd: hwnd,
            uID: TRAY_ICON_ID,
            uFlags: flags,
            uCallbackMessage: WM_TRAY,
            hIcon: icon,
            szTip: [0u16; 128],
            dwState: 0,
            dwStateMask: 0,
            szInfo: [0u16; 256],
            Anonymous: NOTIFYICONDATAW_0 { uVersion: NOTIFYICON_VERSION_4 },
            szInfoTitle: [0u16; 64],
            dwInfoFlags: 0,
            guidItem: GUID {
                data1: 0,
                data2: 0,
                data3: 0,
                data4: [0; 8],
            },
            hBalloonIcon: ptr::null_mut(),
        };
        if let Some(tip) = tooltip {
            let copy_len = tip.len().min(127);
            nid.szTip[..copy_len].copy_from_slice(&wide(tip)[..copy_len]);
        } else if !tip.is_empty() {
            let copy_len = tip.len().min(127);
            nid.szTip[..copy_len].copy_from_slice(&tip[..copy_len]);
        }
        nid
    }

    fn add_icon(hwnd: HWND, tooltip: &str) -> bool {
        let nid = build_nid(hwnd, Some(tooltip), load_our_icon(), NIF_MESSAGE | NIF_ICON | NIF_TIP);
        unsafe { Shell_NotifyIconW(NIM_ADD, &nid as *const _) != 0 }
    }

    fn remove_icon(hwnd: HWND) {
        let nid = build_nid(hwnd, None, ptr::null_mut(), 0);
        unsafe {
            let _ = Shell_NotifyIconW(NIM_DELETE, &nid as *const _);
        }
    }

    fn show_tray_menu(tray_hwnd: HWND) {
        unsafe {
            let mut point = POINT { x: 0, y: 0 };
            if GetCursorPos(&mut point) == 0 {
                return;
            }

            let hmenu = CreatePopupMenu();
            if hmenu.is_null() {
                return;
            }

            AppendMenuW(hmenu, MF_STRING, IDM_PLAYPAUSE as usize, wide("播放 / 暂停").as_ptr());
            AppendMenuW(hmenu, MF_SEPARATOR, 0, ptr::null());
            AppendMenuW(hmenu, MF_STRING, IDM_PREV as usize, wide("上一首").as_ptr());
            AppendMenuW(hmenu, MF_STRING, IDM_NEXT as usize, wide("下一首").as_ptr());
            AppendMenuW(hmenu, MF_SEPARATOR, 0, ptr::null());
            AppendMenuW(hmenu, MF_STRING, IDM_SHOW as usize, wide("显示主窗口").as_ptr());
            AppendMenuW(hmenu, MF_SEPARATOR, 0, ptr::null());
            AppendMenuW(hmenu, MF_STRING, IDM_EXIT as usize, wide("退出 ML Player").as_ptr());

            SetForegroundWindow(tray_hwnd);
            let command = TrackPopupMenu(
                hmenu,
                TPM_RIGHTALIGN | TPM_BOTTOMALIGN | TPM_RETURNCMD,
                point.x,
                point.y,
                0,
                tray_hwnd,
                ptr::null(),
            );
            DestroyMenu(hmenu);
            if command != 0 {
                handle_menu_command(command as u32);
            }
        }
    }

    fn show_main_window() {
        let hwnd = get_main_hwnd();
        if hwnd.is_null() {
            return;
        }
        unsafe {
            if IsIconic(hwnd) != 0 {
                ShowWindow(hwnd, SW_RESTORE);
            } else {
                ShowWindow(hwnd, SW_SHOW);
            }
            SetForegroundWindow(hwnd);
        }
    }

    pub fn hide_main_window() {
        let hwnd = get_main_hwnd();
        if !hwnd.is_null() {
            unsafe {
                ShowWindow(hwnd, SW_HIDE);
            }
        }
    }

    fn toggle_main_window() {
        let hwnd = get_main_hwnd();
        if hwnd.is_null() {
            return;
        }
        unsafe {
            let is_iconic = IsIconic(hwnd) != 0;
            let is_visible = IsWindowVisible(hwnd) != 0;
            if is_iconic || !is_visible {
                show_main_window();
            } else {
                hide_main_window();
            }
        }
    }

    fn handle_menu_command(id: u32) {
        let hwnd = get_main_hwnd();
        match id {
            IDM_SHOW => {
                show_main_window();
            }
            IDM_PLAYPAUSE => {
                if !hwnd.is_null() {
                    unsafe {
                        PostMessageW(hwnd, WM_APP + 1, 0, 0);
                    }
                }
            }
            IDM_PREV => {
                if !hwnd.is_null() {
                    unsafe {
                        PostMessageW(hwnd, WM_APP + 2, 0, 0);
                    }
                }
            }
            IDM_NEXT => {
                if !hwnd.is_null() {
                    unsafe {
                        PostMessageW(hwnd, WM_APP + 3, 0, 0);
                    }
                }
            }
            IDM_EXIT => {
                EXIT_REQUESTED.store(true, Ordering::Release);
                let tray_hwnd = TRAY_HWND.load(Ordering::Acquire) as HWND;
                if !tray_hwnd.is_null() {
                    unsafe {
                        PostMessageW(tray_hwnd, WM_CLOSE, 0, 0);
                    }
                }
            }
            _ => {}
        }
    }

    pub fn retain(handle: TrayHandle) {
        if let Ok(mut slot) = TRAY_HANDLE.lock() {
            *slot = Some(handle);
        }
    }

    pub fn shutdown() {
        if let Ok(mut slot) = TRAY_HANDLE.lock() {
            slot.take();
        }
    }

    pub fn take_exit_requested() -> bool {
        EXIT_REQUESTED.swap(false, Ordering::AcqRel)
    }

    pub fn create_tray(tooltip: &str) -> Result<TrayHandle, String> {
        let tooltip = tooltip.to_string();

        let handle = thread::Builder::new()
            .name("ml-tray".into())
            .spawn(move || unsafe {
                let atom = register_class();
                if atom == 0 {
                    eprintln!("[tray] RegisterClassW 失败");
                    return;
                }
                let hwnd = create_message_window();
                if hwnd.is_null() {
                    eprintln!("[tray] CreateWindowExW 失败");
                    return;
                }
                TRAY_HWND.store(hwnd as isize, Ordering::Relaxed);

                for _ in 0..60 {
                    if MAIN_HWND.load(Ordering::Relaxed) != 0 {
                        break;
                    }
                    thread::sleep(Duration::from_millis(50));
                }

                if !add_icon(hwnd, &tooltip) {
                    eprintln!("[tray] Shell_NotifyIconW(NIM_ADD) 失败");
                    return;
                }

                let mut msg = MSG {
                    hwnd: ptr::null_mut(),
                    message: 0,
                    wParam: 0,
                    lParam: 0,
                    time: 0,
                    pt: POINT { x: 0, y: 0 },
                };
                while GetMessageW(&mut msg, ptr::null_mut(), 0, 0) != 0 {
                    TranslateMessage(&msg);
                    DispatchMessageW(&msg);
                }
                remove_icon(hwnd);
                DestroyWindow(hwnd);
                let _ = UnregisterClassW(wide("MLPlayerTrayWnd").as_ptr(), GetModuleHandleW(ptr::null()));
                TRAY_HWND.store(0, Ordering::Relaxed);
            })
            .map_err(|e| format!("spawn tray thread failed: {e}"))?;

        Ok(TrayHandle {
            thread: Some(handle),
        })
    }

    pub fn update_tray_tooltip(text: &str) {
        let hwnd = TRAY_HWND.load(Ordering::Relaxed) as HWND;
        if hwnd.is_null() {
            return;
        }
        let nid = build_nid(hwnd, Some(text), ptr::null_mut(), NIF_TIP);
        unsafe {
            let _ = Shell_NotifyIconW(NIM_MODIFY, &nid as *const _);
        }
    }

    pub fn set_tray_playing(_playing: bool) {
        // 预留：后续可用 NIM_MODIFY + hIcon 切换播放/暂停图标
    }

    impl Drop for TrayHandle {
        fn drop(&mut self) {
            let hwnd = TRAY_HWND.load(Ordering::Relaxed) as HWND;
            if !hwnd.is_null() {
                unsafe {
                    PostMessageW(hwnd, WM_CLOSE, 0, 0);
                }
            }
            if let Some(t) = self.thread.take() {
                let _ = t.join();
            }
        }
    }
}

#[cfg(target_os = "windows")]
pub use imp::{
    create_tray, get_main_hwnd, hide_main_window, retain, set_main_hwnd, shutdown,
    take_exit_requested, TrayHandle, update_tray_tooltip,
};

#[cfg(not(target_os = "windows"))]
pub struct TrayHandle;

#[cfg(not(target_os = "windows"))]
pub fn create_tray(_tooltip: &str) -> Result<TrayHandle, String> {
    Ok(TrayHandle)
}

#[cfg(not(target_os = "windows"))]
pub fn retain(_handle: TrayHandle) {}

#[cfg(not(target_os = "windows"))]
pub fn shutdown() {}

#[cfg(not(target_os = "windows"))]
pub fn take_exit_requested() -> bool {
    false
}

#[cfg(not(target_os = "windows"))]
pub fn update_tray_tooltip(_text: &str) {}

#[cfg(not(target_os = "windows"))]
pub fn set_main_hwnd(_hwnd: isize) {}

#[cfg(not(target_os = "windows"))]
pub fn get_main_hwnd() -> isize {
    0
}

#[cfg(not(target_os = "windows"))]
pub fn hide_main_window() {}

pub fn set_tray_playing(_playing: bool) {
    #[cfg(target_os = "windows")]
    imp::set_tray_playing(_playing);
}
