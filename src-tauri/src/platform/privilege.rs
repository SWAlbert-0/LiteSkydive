use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct WindowRect {
    pub x: i32,
    pub y: i32,
    pub width: i32,
    pub height: i32,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ForegroundWindowInfo {
    pub hwnd: isize,
    pub pid: u32,
    pub title: String,
    pub exe_name: String,
    pub rect: WindowRect,
    pub is_elevated: bool,
}

/// Checks whether the current LiteSkydive process is running with Administrator privileges.
#[cfg(windows)]
pub fn is_process_elevated() -> bool {
    use std::mem::size_of;
    use windows::Win32::Foundation::{CloseHandle, HANDLE};
    use windows::Win32::Security::{
        GetTokenInformation, TokenElevation, TOKEN_ELEVATION, TOKEN_QUERY,
    };
    use windows::Win32::System::Threading::{GetCurrentProcess, OpenProcessToken};

    unsafe {
        let mut token = HANDLE::default();
        if OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token).is_err() {
            return false;
        }
        let mut elevation = TOKEN_ELEVATION::default();
        let mut ret_len = 0u32;
        let ok = GetTokenInformation(
            token,
            TokenElevation,
            Some(&mut elevation as *mut _ as *mut _),
            size_of::<TOKEN_ELEVATION>() as u32,
            &mut ret_len,
        )
        .is_ok();
        let _ = CloseHandle(token);
        ok && elevation.TokenIsElevated != 0
    }
}

#[cfg(not(windows))]
pub fn is_process_elevated() -> bool {
    false
}

/// Relaunches the current executable with UAC elevation (`runas`).
#[cfg(windows)]
pub fn restart_as_admin() -> Result<(), String> {
    use std::os::windows::ffi::OsStrExt;
    use windows::core::PCWSTR;
    use windows::Win32::Foundation::HWND;
    use windows::Win32::UI::Shell::ShellExecuteW;
    use windows::Win32::UI::WindowsAndMessaging::SW_SHOWNORMAL;

    let exe = std::env::current_exe().map_err(|e| format!("获取可执行文件路径失败: {e}"))?;
    let verb: Vec<u16> = "runas\0".encode_utf16().collect();
    let file: Vec<u16> = exe.as_os_str().encode_wide().chain(Some(0)).collect();

    let hinst = unsafe {
        ShellExecuteW(
            HWND::default(),
            PCWSTR(verb.as_ptr()),
            PCWSTR(file.as_ptr()),
            PCWSTR::null(),
            PCWSTR::null(),
            SW_SHOWNORMAL,
        )
    };
    if (hinst.0 as isize) <= 32 {
        return Err(format!("请求管理员权限失败或被用户取消 (code={})", hinst.0 as isize));
    }
    Ok(())
}

#[cfg(not(windows))]
pub fn restart_as_admin() -> Result<(), String> {
    Err("仅支持 Windows 平台提权".to_string())
}

#[cfg(windows)]
unsafe fn is_pid_elevated(pid: u32) -> (String, bool) {
    use std::mem::size_of;
    use windows::core::PWSTR;
    use windows::Win32::Foundation::{CloseHandle, HANDLE};
    use windows::Win32::Security::{
        GetTokenInformation, TokenElevation, TOKEN_ELEVATION, TOKEN_QUERY,
    };
    use windows::Win32::System::Threading::{
        OpenProcess, OpenProcessToken, QueryFullProcessImageNameW, PROCESS_NAME_WIN32,
        PROCESS_QUERY_LIMITED_INFORMATION,
    };

    let mut exe_name = String::new();
    let mut target_elevated = false;

    if pid != 0 {
        if let Ok(proc_handle) = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid) {
            let mut path_buf = vec![0u16; 512];
            let mut size = path_buf.len() as u32;
            if QueryFullProcessImageNameW(
                proc_handle,
                PROCESS_NAME_WIN32,
                PWSTR(path_buf.as_mut_ptr()),
                &mut size,
            )
            .is_ok()
            {
                let full_path = String::from_utf16_lossy(&path_buf[..size as usize]);
                if let Some(name) = std::path::Path::new(&full_path)
                    .file_name()
                    .and_then(|n| n.to_str())
                {
                    exe_name = name.to_string();
                }
            }

            let mut token = HANDLE::default();
            if OpenProcessToken(proc_handle, TOKEN_QUERY, &mut token).is_ok() {
                let mut elev = TOKEN_ELEVATION::default();
                let mut ret_len = 0u32;
                if GetTokenInformation(
                    token,
                    TokenElevation,
                    Some(&mut elev as *mut _ as *mut _),
                    size_of::<TOKEN_ELEVATION>() as u32,
                    &mut ret_len,
                )
                .is_ok()
                {
                    target_elevated = elev.TokenIsElevated != 0;
                }
                let _ = CloseHandle(token);
            } else if !is_process_elevated() {
                // When OpenProcessToken fails with ACCESS_DENIED from a non-elevated process,
                // the target window is very likely elevated or protected (UIPI boundary).
                target_elevated = true;
            }

            let _ = CloseHandle(proc_handle);
        } else if !is_process_elevated() {
            target_elevated = true;
        }
    }

    (exe_name, target_elevated)
}

#[cfg(windows)]
unsafe fn window_info_from_hwnd(hwnd: windows::Win32::Foundation::HWND) -> Option<ForegroundWindowInfo> {
    use windows::Win32::Foundation::RECT;
    use windows::Win32::UI::WindowsAndMessaging::{
        GetWindowRect, GetWindowTextLengthW, GetWindowTextW, GetWindowThreadProcessId,
    };

    if hwnd.0.is_null() {
        return None;
    }

    let len = GetWindowTextLengthW(hwnd);
    let title = if len > 0 {
        let mut buf = vec![0u16; (len as usize) + 1];
        let copied = GetWindowTextW(hwnd, &mut buf);
        String::from_utf16_lossy(&buf[..copied as usize])
    } else {
        String::new()
    };

    let mut rect = RECT::default();
    let _ = GetWindowRect(hwnd, &mut rect);

    let mut pid = 0u32;
    GetWindowThreadProcessId(hwnd, Some(&mut pid));
    let (exe_name, target_elevated) = is_pid_elevated(pid);

    Some(ForegroundWindowInfo {
        hwnd: hwnd.0 as isize,
        pid,
        title,
        exe_name,
        rect: WindowRect {
            x: rect.left,
            y: rect.top,
            width: rect.right - rect.left,
            height: rect.bottom - rect.top,
        },
        is_elevated: target_elevated,
    })
}

/// Lightweight (< 5ms) foreground window metadata collector for privacy checks,
/// window-switch detection, and UIPI privilege boundary checks.
#[cfg(windows)]
pub fn foreground_window_info() -> Option<ForegroundWindowInfo> {
    use windows::Win32::UI::WindowsAndMessaging::GetForegroundWindow;

    unsafe { window_info_from_hwnd(GetForegroundWindow()) }
}

#[cfg(not(windows))]
pub fn foreground_window_info() -> Option<ForegroundWindowInfo> {
    None
}

/// Inspects the actual target window under a physical screen coordinate `(x, y)` (walking up to
/// its `GA_ROOT` top-level window while also checking the child HWND's own PID for cross-process
/// embedded controls). Critical for detecting UIPI elevation on unfocused Administrator windows
/// (e.g. game launchers that opened behind the pill or desktop after UAC).
#[cfg(windows)]
pub fn window_info_at_point(x: i32, y: i32) -> Option<ForegroundWindowInfo> {
    use windows::Win32::Foundation::POINT;
    use windows::Win32::UI::WindowsAndMessaging::{
        GetAncestor, GetWindowThreadProcessId, WindowFromPoint, GA_ROOT,
    };

    unsafe {
        let hit = WindowFromPoint(POINT { x, y });
        if hit.0.is_null() {
            return None;
        }
        let root = GetAncestor(hit, GA_ROOT);
        let top = if root.0.is_null() { hit } else { root };
        let mut info = window_info_from_hwnd(top)?;

        if hit.0 != top.0 {
            let mut child_pid = 0u32;
            GetWindowThreadProcessId(hit, Some(&mut child_pid));
            if child_pid != 0 && child_pid != info.pid {
                let (child_exe, child_elevated) = is_pid_elevated(child_pid);
                if child_elevated {
                    info.is_elevated = true;
                    if info.exe_name.is_empty() && !child_exe.is_empty() {
                        info.exe_name = child_exe;
                    }
                }
            }
        }
        Some(info)
    }
}

#[cfg(not(windows))]
pub fn window_info_at_point(_x: i32, _y: i32) -> Option<ForegroundWindowInfo> {
    None
}
