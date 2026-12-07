#[cfg(target_os = "windows")]
pub fn find_window() -> Option<isize> {
    use std::thread;
    use std::time::Duration;

    use windows_sys::Win32::Foundation::{HWND, LPARAM};
    use windows_sys::Win32::System::Threading::GetCurrentProcessId;
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        EnumWindows, GetWindowThreadProcessId, IsWindowVisible,
    };

    unsafe extern "system" fn find(hwnd: HWND, lparam: LPARAM) -> i32 {
        let target = &mut *(lparam as *mut (u32, Option<HWND>));
        let mut pid = 0u32;
        GetWindowThreadProcessId(hwnd, &mut pid);
        if pid == target.0 && IsWindowVisible(hwnd) != 0 {
            target.1 = Some(hwnd);
            return 0;
        }
        1
    }

    let process_id = unsafe { GetCurrentProcessId() };
    let mut target = (process_id, Option::<HWND>::None);
    for _ in 0..20 {
        unsafe { EnumWindows(Some(find), &mut target as *mut _ as LPARAM) };
        if target.1.is_some() {
            break;
        }
        thread::sleep(Duration::from_millis(50));
    }
    target.1.map(|hwnd| hwnd as isize)
}

#[cfg(target_os = "windows")]
pub fn apply() {
    use std::os::windows::ffi::OsStrExt;
    use std::path::PathBuf;

    use windows_sys::Win32::UI::WindowsAndMessaging::{
        ICON_BIG, ICON_SMALL, IMAGE_ICON, LR_DEFAULTSIZE, LR_LOADFROMFILE, LoadImageW, SendMessageW,
        WM_SETICON,
    };

    let Some(hwnd) = find_window() else {
        return;
    };
    let icon_path = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("assets")
        .join("icon.ico");
    let mut wide = icon_path.as_os_str().encode_wide().collect::<Vec<u16>>();
    wide.push(0);

    unsafe {
        let hicon = LoadImageW(
            std::ptr::null_mut(),
            wide.as_ptr(),
            IMAGE_ICON,
            0,
            0,
            LR_LOADFROMFILE | LR_DEFAULTSIZE,
        );
        if hicon.is_null() {
            return;
        }
        SendMessageW(hwnd as _, WM_SETICON, ICON_BIG as usize, hicon as isize);
        SendMessageW(hwnd as _, WM_SETICON, ICON_SMALL as usize, hicon as isize);
    }
}

#[cfg(not(target_os = "windows"))]
pub fn find_window() -> Option<isize> {
    None
}

#[cfg(not(target_os = "windows"))]
pub fn apply() {}
