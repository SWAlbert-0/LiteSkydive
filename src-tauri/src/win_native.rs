use base64::Engine;
use image::{imageops::FilterType, ImageFormat, RgbaImage};
use serde::Serialize;
use std::io::Cursor;
use std::sync::atomic::{AtomicBool, AtomicI32, AtomicU64, Ordering};
use std::time::{Instant, SystemTime, UNIX_EPOCH};
use tauri::{AppHandle, Emitter};

#[cfg(windows)]
use windows::{
    core::PCWSTR,
    Win32::{
        Foundation::{CloseHandle, HANDLE, HWND, LPARAM, LRESULT, POINT, RECT, WPARAM},
        Graphics::Gdi::{
            BitBlt, CreateCompatibleBitmap, CreateCompatibleDC, DeleteDC, DeleteObject, GetDC,
            GetDIBits, ReleaseDC, SelectObject, BITMAPINFO, BITMAPINFOHEADER, BI_RGB, CAPTUREBLT,
            DIB_RGB_COLORS, SRCCOPY,
        },
        Security::{GetTokenInformation, TokenElevation, TOKEN_ELEVATION, TOKEN_QUERY},
        System::{
            Diagnostics::ToolHelp::{
                CreateToolhelp32Snapshot, Process32FirstW, Process32NextW, PROCESSENTRY32W,
                TH32CS_SNAPPROCESS,
            },
            LibraryLoader::GetModuleHandleW,
            Threading::{
                GetCurrentProcess, OpenProcess, OpenProcessToken,
                PROCESS_QUERY_LIMITED_INFORMATION,
            },
        },
        UI::{
            Input::KeyboardAndMouse::{
                GetAsyncKeyState, ReleaseCapture, SendInput, INPUT, INPUT_0, INPUT_KEYBOARD,
                INPUT_MOUSE, KEYBDINPUT, KEYEVENTF_EXTENDEDKEY, KEYEVENTF_KEYUP, KEYEVENTF_UNICODE,
                MOUSEEVENTF_ABSOLUTE, MOUSEEVENTF_LEFTDOWN, MOUSEEVENTF_LEFTUP, MOUSEEVENTF_MOVE,
                MOUSEEVENTF_RIGHTDOWN, MOUSEEVENTF_RIGHTUP, MOUSEEVENTF_VIRTUALDESK,
                MOUSEEVENTF_WHEEL, MOUSEINPUT, VIRTUAL_KEY, VK_BACK, VK_CONTROL, VK_DELETE,
                VK_DOWN, VK_END, VK_ESCAPE, VK_F1, VK_F10, VK_F11, VK_F12, VK_F2, VK_F3, VK_F4,
                VK_F5, VK_F6, VK_F7, VK_F8, VK_F9, VK_HOME, VK_LEFT, VK_LMENU, VK_LWIN, VK_MENU,
                VK_NEXT, VK_PRIOR, VK_RETURN, VK_RIGHT, VK_RMENU, VK_SHIFT, VK_SPACE, VK_TAB,
                VK_UP,
            },
            Shell::ShellExecuteW,
            WindowsAndMessaging::{
                BringWindowToTop, CallNextHookEx, DispatchMessageW, GetCursorPos,
                GetMessageW, GetSystemMetrics, GetWindowLongPtrW, GetWindowRect,
                GetWindowThreadProcessId, PostMessageW,
                SetForegroundWindow, SetWindowDisplayAffinity, SetWindowLongPtrW, SetWindowPos,
                SetWindowsHookExW, ShowWindow, TranslateMessage, UnhookWindowsHookEx,
                WindowFromPoint, GWL_EXSTYLE, HTCAPTION, HWND_TOPMOST, KBDLLHOOKSTRUCT,
                LLMHF_INJECTED, MSG, MSLLHOOKSTRUCT, SM_CXSCREEN, SM_CXVIRTUALSCREEN,
                SM_CYSCREEN, SM_CYVIRTUALSCREEN, SM_XVIRTUALSCREEN, SM_YVIRTUALSCREEN,
                SWP_NOACTIVATE, SWP_NOMOVE, SWP_NOSIZE, SW_HIDE, SW_RESTORE, SW_SHOWNORMAL,
                SW_SHOWNOACTIVATE, WDA_EXCLUDEFROMCAPTURE, WDA_NONE, WH_KEYBOARD_LL, WH_MOUSE_LL,
                WM_KEYDOWN, WM_MOUSEMOVE, WM_NCLBUTTONDOWN, WM_SYSKEYDOWN, WS_EX_LAYERED,
                WS_EX_NOACTIVATE, WS_EX_TOOLWINDOW, WS_EX_TOPMOST, WS_EX_TRANSPARENT,
            },
        },
    },
};

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct CaptureResult {
    pub screen_width: u32,
    pub screen_height: u32,
    pub output_width: u32,
    pub output_height: u32,
    pub capture_ms: u64,
    pub encode_ms: u64,
    pub data_url: String,
    #[serde(skip)]
    pub fingerprint: Vec<u8>,
    #[serde(skip)]
    pub frame_id: u64,
    #[serde(skip)]
    pub captured_at_ms: u64,
    #[serde(skip)]
    pub source: (std::sync::Arc<Vec<u8>>, u32, u32),
}

pub fn frame_diff_ratio(a: &[u8], b: &[u8]) -> f32 {
    if a.is_empty() || a.len() != b.len() {
        return 1.0;
    }
    let mut diff_sum: u64 = 0;
    for (&x, &y) in a.iter().zip(b.iter()) {
        diff_sum += (x as i32 - y as i32).unsigned_abs() as u64;
    }
    (diff_sum as f32) / ((a.len() as f32) * 255.0)
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct HookSignal {
    pub kind: String, // "double_esc" | "wake_shortcut" | "physical_mouse_override"
    pub detail: String,
}

// Atomic state shared with Windows low-level hook callbacks
static HOOK_AI_ACTIVE: AtomicBool = AtomicBool::new(false);
static HOOK_DOUBLE_ESC_ENABLED: AtomicBool = AtomicBool::new(true);
static HOOK_MOUSE_OVERRIDE_ENABLED: AtomicBool = AtomicBool::new(true);
static LAST_ESC_MS: AtomicU64 = AtomicU64::new(0);
static LAST_WAKE_MS: AtomicU64 = AtomicU64::new(0);
static LAST_PHYS_X: AtomicI32 = AtomicI32::new(i32::MIN);
static LAST_PHYS_Y: AtomicI32 = AtomicI32::new(i32::MIN);
static HOOK_SENDER: std::sync::OnceLock<std::sync::mpsc::Sender<HookSignal>> =
    std::sync::OnceLock::new();

pub fn update_hook_flags(ai_active: bool, double_esc: bool, mouse_override: bool) {
    HOOK_AI_ACTIVE.store(ai_active, Ordering::Relaxed);
    HOOK_DOUBLE_ESC_ENABLED.store(double_esc, Ordering::Relaxed);
    HOOK_MOUSE_OVERRIDE_ENABLED.store(mouse_override, Ordering::Relaxed);
    if !ai_active {
        LAST_PHYS_X.store(i32::MIN, Ordering::Relaxed);
        LAST_PHYS_Y.store(i32::MIN, Ordering::Relaxed);
    }
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

#[cfg(windows)]
pub fn get_primary_screen_size() -> (i32, i32) {
    unsafe { (GetSystemMetrics(SM_CXSCREEN), GetSystemMetrics(SM_CYSCREEN)) }
}

#[cfg(not(windows))]
pub fn get_primary_screen_size() -> (i32, i32) {
    (1920, 1080)
}

#[cfg(windows)]
pub fn configure_overlay_hwnd(hwnd_raw: isize, exclude_from_capture: bool) -> Result<(), String> {
    unsafe {
        let hwnd = HWND(hwnd_raw as *mut core::ffi::c_void);
        let cur = GetWindowLongPtrW(hwnd, GWL_EXSTYLE);
        let desired = cur
            | (WS_EX_TOPMOST.0 as isize)
            | (WS_EX_TOOLWINDOW.0 as isize)
            | (WS_EX_NOACTIVATE.0 as isize)
            | (WS_EX_LAYERED.0 as isize)
            | (WS_EX_TRANSPARENT.0 as isize);
        SetWindowLongPtrW(hwnd, GWL_EXSTYLE, desired);

        let affinity = if exclude_from_capture {
            WDA_EXCLUDEFROMCAPTURE
        } else {
            WDA_NONE
        };
        SetWindowDisplayAffinity(hwnd, affinity)
            .map_err(|e| format!("SetWindowDisplayAffinity(overlay) 失败: {e}"))?;
    }
    Ok(())
}

#[cfg(windows)]
pub fn configure_pill_hwnd(hwnd_raw: isize, exclude_from_capture: bool) -> Result<(), String> {
    unsafe {
        let hwnd = HWND(hwnd_raw as *mut core::ffi::c_void);
        let cur = GetWindowLongPtrW(hwnd, GWL_EXSTYLE);
        let desired = cur | (WS_EX_TOPMOST.0 as isize) | (WS_EX_TOOLWINDOW.0 as isize);
        SetWindowLongPtrW(hwnd, GWL_EXSTYLE, desired);

        let affinity = if exclude_from_capture {
            WDA_EXCLUDEFROMCAPTURE
        } else {
            WDA_NONE
        };
        SetWindowDisplayAffinity(hwnd, affinity)
            .map_err(|e| format!("SetWindowDisplayAffinity(pill) 失败: {e}"))?;
    }
    Ok(())
}

#[cfg(windows)]
pub fn show_window_no_activate(hwnd_raw: isize) {
    unsafe {
        let hwnd = HWND(hwnd_raw as *mut core::ffi::c_void);
        let _ = ShowWindow(hwnd, SW_SHOWNOACTIVATE);
        let _ = SetWindowPos(
            hwnd,
            HWND_TOPMOST,
            0,
            0,
            0,
            0,
            SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE,
        );
    }
}

#[cfg(windows)]
pub fn ensure_window_topmost(hwnd_raw: isize) {
    unsafe {
        let hwnd = HWND(hwnd_raw as *mut core::ffi::c_void);
        let _ = SetWindowPos(
            hwnd,
            HWND_TOPMOST,
            0,
            0,
            0,
            0,
            SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE,
        );
    }
}

#[cfg(not(windows))]
pub fn ensure_window_topmost(_hwnd_raw: isize) {}

#[cfg(windows)]
pub fn hide_window_fast(hwnd_raw: isize) {
    unsafe {
        let hwnd = HWND(hwnd_raw as *mut core::ffi::c_void);
        let _ = ShowWindow(hwnd, SW_HIDE);
    }
}

#[cfg(windows)]
pub fn get_window_rect(hwnd_raw: isize) -> Option<(i32, i32, i32, i32)> {
    unsafe {
        let hwnd = HWND(hwnd_raw as *mut core::ffi::c_void);
        let mut r = RECT::default();
        if GetWindowRect(hwnd, &mut r).is_ok() {
            Some((r.left, r.top, r.right, r.bottom))
        } else {
            None
        }
    }
}

#[cfg(windows)]
pub fn begin_native_drag(hwnd_raw: isize) {
    unsafe {
        let hwnd = HWND(hwnd_raw as *mut core::ffi::c_void);
        let _ = SetForegroundWindow(hwnd);
        let _ = ReleaseCapture();
        let _ = PostMessageW(hwnd, WM_NCLBUTTONDOWN, WPARAM(HTCAPTION as usize), LPARAM(0));
    }
}

#[cfg(windows)]
pub(crate) fn primary_pixels() -> Result<(u32, u32, Vec<u8>), String> {
    let (w, h, rgba) = unsafe {
        let width = GetSystemMetrics(SM_CXSCREEN);
        let height = GetSystemMetrics(SM_CYSCREEN);
        if width <= 0 || height <= 0 {
            return Err("无法获取主显示器分辨率".to_string());
        }

        let screen_dc = GetDC(HWND::default());
        if screen_dc.is_invalid() {
            return Err("GetDC 失败".to_string());
        }
        let mem_dc = CreateCompatibleDC(screen_dc);
        let bitmap = CreateCompatibleBitmap(screen_dc, width, height);
        let old_obj = SelectObject(mem_dc, bitmap);

        let blt_res = BitBlt(
            mem_dc,
            0,
            0,
            width,
            height,
            screen_dc,
            0,
            0,
            SRCCOPY | CAPTUREBLT,
        );

        let mut bmi = BITMAPINFO {
            bmiHeader: BITMAPINFOHEADER {
                biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
                biWidth: width,
                biHeight: -height, // top-down DIB
                biPlanes: 1,
                biBitCount: 32,
                biCompression: BI_RGB.0,
                ..Default::default()
            },
            ..Default::default()
        };

        let mut buf = vec![0u8; (width * height * 4) as usize];
        let lines = if blt_res.is_ok() {
            GetDIBits(
                mem_dc,
                bitmap,
                0,
                height as u32,
                Some(buf.as_mut_ptr() as *mut core::ffi::c_void),
                &mut bmi,
                DIB_RGB_COLORS,
            )
        } else {
            0
        };

        SelectObject(mem_dc, old_obj);
        let _ = DeleteObject(bitmap);
        let _ = DeleteDC(mem_dc);
        ReleaseDC(HWND::default(), screen_dc);

        if blt_res.is_err() || lines != height {
            return Err("BitBlt/GetDIBits 截屏失败".to_string());
        }

        // Convert BGRA -> RGBA in place
        for px in buf.chunks_exact_mut(4) {
            px.swap(0, 2);
            px[3] = 255;
        }
        (width as u32, height as u32, buf)
    };

    Ok((w, h, rgba))
}

#[cfg(windows)]
pub fn hud_ocr() -> String {
    use crate::ocr_engine::{extract_ocr_anchors_from_rgb, format_ocr_summary};
    let Ok((w, h, rgba)) = primary_pixels() else {
        return String::new();
    };
    let (cw, ch) = (w / 4, h * 15 / 100);
    if cw == 0 || ch == 0 {
        return String::new();
    }
    // Join the two native-resolution corners, then map OCR centres back to screen space.
    let mut rgb = Vec::with_capacity((cw * ch * 6) as usize);
    for row in rgba.chunks_exact(w as usize * 4).take(ch as usize) {
        let len = cw as usize * 4;
        for part in [&row[..len], &row[row.len() - len..]] {
            for pixel in part.chunks_exact(4) {
                rgb.extend_from_slice(&pixel[..3]);
            }
        }
    }
    let (mut anchors, _) = extract_ocr_anchors_from_rgb(&rgb, cw * 2, ch, 12);
    for a in &mut anchors {
        a.norm_x = a.norm_x / 2 + if a.norm_x >= 500 { 500 } else { 0 };
        a.norm_y = a.norm_y * 15 / 100;
    }
    format_ocr_summary(&anchors)
}

#[cfg(windows)]
pub fn capture_primary_screen(max_width: u32) -> Result<CaptureResult, String> {
    let t0 = Instant::now();
    let (w, h, rgba) = primary_pixels()?;
    let capture_ms = t0.elapsed().as_millis() as u64;
    let t1 = Instant::now();

    let img = RgbaImage::from_raw(w, h, rgba).ok_or("构建 RgbaImage 失败")?;
    let fingerprint = rgba_signature(&img, w, h);
    let resized = if max_width > 0 && w > max_width {
        let target_h = ((h as f64) * (max_width as f64) / (w as f64)).round() as u32;
        image::imageops::resize(&img, max_width, target_h.max(1), FilterType::Triangle)
    } else {
        img
    };

    let (out_w, out_h) = (resized.width(), resized.height());
    let rgb = image::DynamicImage::ImageRgba8(resized).to_rgb8();
    let mut jpeg_bytes = Cursor::new(Vec::new());
    rgb.write_to(&mut jpeg_bytes, ImageFormat::Jpeg)
        .map_err(|e| format!("JPEG 编码失败: {e}"))?;
    let encode_ms = t1.elapsed().as_millis() as u64;

    let b64 = base64::engine::general_purpose::STANDARD.encode(jpeg_bytes.into_inner());
    Ok(CaptureResult {
        screen_width: w,
        screen_height: h,
        output_width: out_w,
        output_height: out_h,
        capture_ms,
        encode_ms,
        data_url: format!("data:image/jpeg;base64,{b64}"),
        fingerprint,
        frame_id: crate::lifecycle::next_id(),
        captured_at_ms: crate::lifecycle::now_ms(),
        source: (std::sync::Arc::new(rgb.into_raw()), out_w, out_h),
    })
}

#[cfg(windows)]
pub fn capture_fingerprint_only() -> Result<Vec<u8>, String> {
    capture_signature().map(|(_, _, fp)| fp)
}

#[cfg(windows)]
pub fn capture_signature() -> Result<(u32, u32, Vec<u8>), String> {
    let (w, h, rgba) = primary_pixels()?;
    Ok((w, h, rgba_signature(&rgba, w, h)))
}

// Sample identical physical pixel centres across GDI, DXGI and JPEG sizes.
pub(crate) fn screen_signature(w: u32, h: u32, pixel: impl Fn(usize, usize) -> [u8; 3]) -> Vec<u8> {
    let mut result = Vec::with_capacity(2560);
    for y in 0..40 {
        for x in 0..64 {
            let [r, g, b] = pixel((2 * x + 1) * w as usize / 128, (2 * y + 1) * h as usize / 80);
            result.push(((3 * r as u16 + 6 * g as u16 + b as u16) / 10) as u8);
        }
    }
    result
}

fn rgba_signature(data: &[u8], w: u32, h: u32) -> Vec<u8> {
    screen_signature(w, h, |x, y| {
        let i = 4 * (y * w as usize + x);
        [data[i], data[i + 1], data[i + 2]]
    })
}

#[cfg(windows)]
fn is_process_handle_elevated(proc_handle: HANDLE) -> Option<bool> {
    unsafe {
        let mut token = HANDLE::default();
        if OpenProcessToken(proc_handle, TOKEN_QUERY, &mut token).is_err() {
            return None;
        }
        let mut elevation = TOKEN_ELEVATION::default();
        let mut ret_len = 0u32;
        let ok = GetTokenInformation(
            token,
            TokenElevation,
            Some(&mut elevation as *mut _ as *mut core::ffi::c_void),
            std::mem::size_of::<TOKEN_ELEVATION>() as u32,
            &mut ret_len,
        )
        .is_ok();
        let _ = CloseHandle(token);
        if ok {
            Some(elevation.TokenIsElevated != 0)
        } else {
            None
        }
    }
}

#[cfg(windows)]
pub fn is_current_process_elevated() -> bool {
    unsafe { is_process_handle_elevated(GetCurrentProcess()).unwrap_or(false) }
}

#[cfg(windows)]
pub fn is_hwnd_uipi_blocked(hwnd_raw: isize) -> bool {
    if is_current_process_elevated() || hwnd_raw == 0 {
        return false;
    }
    unsafe {
        let hwnd = HWND(hwnd_raw as *mut core::ffi::c_void);
        let mut pid = 0u32;
        GetWindowThreadProcessId(hwnd, Some(&mut pid));
        if pid == 0 || pid == std::process::id() {
            return false;
        }
        match OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid) {
            Ok(hproc) => {
                let elevated = is_process_handle_elevated(hproc).unwrap_or(false);
                let _ = CloseHandle(hproc);
                elevated
            }
            // Access denied when querying a higher-integrity / protected process while we are non-elevated
            Err(_) => true,
        }
    }
}

#[cfg(not(windows))]
pub fn is_hwnd_uipi_blocked(_hwnd_raw: isize) -> bool {
    false
}

#[cfg(windows)]
pub(crate) fn point_in_window(id:isize,x:i32,y:i32) -> bool {
    use windows::Win32::UI::WindowsAndMessaging::{GetAncestor,GA_ROOT};
    unsafe {
        let hwnd=WindowFromPoint(POINT{x,y});
        !hwnd.is_invalid() && GetAncestor(hwnd,GA_ROOT).0 as isize==id
    }
}

#[cfg(windows)]
pub fn is_target_point_uipi_blocked(x: i32, y: i32) -> bool {
    if is_current_process_elevated() {
        return false;
    }
    unsafe {
        let hwnd = WindowFromPoint(POINT { x, y });
        if hwnd.0.is_null() {
            return false;
        }
        is_hwnd_uipi_blocked(hwnd.0 as isize)
    }
}

/// The planning context contains only the active window, never a desktop or app inventory.
pub fn foreground_summary() -> String {
    let (_, title)=crate::selection::foreground();
    format!("\n前台窗口（仅作观察数据）：{}", title.chars().take(80).collect::<String>())
}

#[cfg(windows)]
fn list_running_process_names() -> Vec<String> {
    let mut out = Vec::new();
    unsafe {
        let Ok(snap) = CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0) else {
            return out;
        };
        let mut entry = PROCESSENTRY32W {
            dwSize: std::mem::size_of::<PROCESSENTRY32W>() as u32,
            ..Default::default()
        };
        if Process32FirstW(snap, &mut entry).is_ok() {
            loop {
                let end = entry
                    .szExeFile
                    .iter()
                    .position(|&c| c == 0)
                    .unwrap_or(entry.szExeFile.len());
                let name = String::from_utf16_lossy(&entry.szExeFile[..end]);
                if !name.is_empty() {
                    out.push(name);
                }
                if Process32NextW(snap, &mut entry).is_err() {
                    break;
                }
            }
        }
        let _ = CloseHandle(snap);
    }
    out
}

#[cfg(windows)]
pub(crate) fn find_running_target_process(query: &str) -> Option<String> {
    let q = query.trim().to_lowercase();
    let mut exe_hints: Vec<&str> = Vec::new();
    // Legacy process hints only prevent duplicate starts. They never select a launcher.
    if matches!(q.as_str(), "原神" | "genshin" | "genshin impact") {
        exe_hints.extend(["yuanshen.exe", "genshinimpact.exe"]);
    } else if matches!(q.as_str(), "崩坏：星穹铁道" | "星穹铁道" | "崩铁" | "星铁" | "star rail" | "honkai: star rail") {
        exe_hints.push("starrail.exe");
    } else if matches!(q.as_str(), "绝区零" | "zenless zone zero" | "zzz") {
        exe_hints.push("zenlesszonezero.exe");
    } else if matches!(q.as_str(), "鸣潮" | "wuthering waves") {
        exe_hints.push("client-win64-shipping.exe");
    }
    if exe_hints.is_empty() {
        return None;
    }
    let procs = list_running_process_names();
    for p in procs {
        let pl = p.to_lowercase();
        if exe_hints.iter().any(|h| pl == *h) {
            return Some(p);
        }
    }
    None
}

#[cfg(windows)]
pub(crate) fn focus_window(hwnd_raw: isize, minimized: bool) -> Result<(), String> {
    if is_hwnd_uipi_blocked(hwnd_raw) {
        return Err("UIPI_ELEVATION_REQUIRED:目标窗口为管理员权限，请先核实权限".into());
    }
    unsafe {
        let hwnd = HWND(hwnd_raw as *mut core::ffi::c_void);
        if minimized { let _ = ShowWindow(hwnd, SW_RESTORE); }
        let _ = BringWindowToTop(hwnd);
        let _ = SetForegroundWindow(hwnd);
    }
    Ok(())
}

#[cfg(windows)]
pub(crate) fn open_shortcut(path: &std::path::Path) -> Result<(), String> {
    use std::os::windows::ffi::OsStrExt;
    let file: Vec<u16> = path.as_os_str().encode_wide().chain(std::iter::once(0)).collect();
    let verb: Vec<u16> = "open\0".encode_utf16().collect();
    let result = unsafe { ShellExecuteW(HWND::default(), PCWSTR(verb.as_ptr()), PCWSTR(file.as_ptr()),
        PCWSTR::null(), PCWSTR::null(), SW_SHOWNORMAL) };
    if result.0 as isize <= 32 { return Err(format!("启动快捷方式失败 (code={})", result.0 as isize)); }
    Ok(())
}

#[cfg(windows)]
pub fn relaunch_as_admin() -> Result<(), String> {
    let exe = std::env::current_exe().map_err(|e| format!("获取当前程序路径失败: {e}"))?;
    let exe_str = exe.to_string_lossy().to_string();
    let verb: Vec<u16> = "runas\0".encode_utf16().collect();
    let file: Vec<u16> = exe_str.encode_utf16().chain(std::iter::once(0)).collect();
    unsafe {
        let res = ShellExecuteW(
            HWND::default(),
            PCWSTR(verb.as_ptr()),
            PCWSTR(file.as_ptr()),
            PCWSTR::null(),
            PCWSTR::null(),
            SW_SHOWNORMAL,
        );
        if (res.0 as isize) <= 32 {
            return Err("管理员提权启动被取消或失败".to_string());
        }
    }
    Ok(())
}

#[cfg(windows)]
pub fn get_cursor_pos() -> (i32, i32) {
    unsafe {
        let mut pt = POINT::default();
        if GetCursorPos(&mut pt).is_ok() {
            (pt.x, pt.y)
        } else {
            (0, 0)
        }
    }
}

#[cfg(not(windows))]
pub fn get_cursor_pos() -> (i32, i32) {
    (0, 0)
}

#[cfg(windows)]
pub fn send_mouse_move_rel(dx: i32, dy: i32) -> Result<(), String> {
    // Split large relative movements into smooth 12ms increments so 3D games / viewports track naturally
    let dist = ((dx as f64).hypot(dy as f64)).round() as i32;
    let steps = (dist / 24).clamp(1, 16);
    let mut sent_x = 0;
    let mut sent_y = 0;
    for i in 1..=steps {
        let target_x = ((dx as f64) * (i as f64) / (steps as f64)).round() as i32;
        let target_y = ((dy as f64) * (i as f64) / (steps as f64)).round() as i32;
        let step_dx = target_x - sent_x;
        let step_dy = target_y - sent_y;
        sent_x = target_x;
        sent_y = target_y;
        if step_dx == 0 && step_dy == 0 {
            continue;
        }
        let input = INPUT {
            r#type: INPUT_MOUSE,
            Anonymous: INPUT_0 {
                mi: MOUSEINPUT {
                    dx: step_dx,
                    dy: step_dy,
                    mouseData: 0,
                    dwFlags: MOUSEEVENTF_MOVE,
                    time: 0,
                    dwExtraInfo: 0,
                },
            },
        };
        let sent = unsafe { SendInput(&[input], std::mem::size_of::<INPUT>() as i32) };
        if sent == 0 {
            return Err("SendInput(mouse_move_rel) 失败".to_string());
        }
        if steps > 1 && i < steps {
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
    }
    Ok(())
}

#[cfg(windows)]
struct KeyUpGuard {
    vk: VIRTUAL_KEY,
    ext: windows::Win32::UI::Input::KeyboardAndMouse::KEYBD_EVENT_FLAGS,
    active: bool,
}

#[cfg(windows)]
impl Drop for KeyUpGuard {
    fn drop(&mut self) {
        if self.active {
            let up = INPUT {
                r#type: INPUT_KEYBOARD,
                Anonymous: INPUT_0 {
                    ki: KEYBDINPUT {
                        wVk: self.vk,
                        wScan: 0,
                        dwFlags: KEYEVENTF_KEYUP | self.ext,
                        time: 0,
                        dwExtraInfo: 0,
                    },
                },
            };
            unsafe { SendInput(&[up], std::mem::size_of::<INPUT>() as i32) };
            self.active = false;
        }
    }
}

#[cfg(windows)]
struct MouseLeftUpGuard {
    active: bool,
}

#[cfg(windows)]
impl Drop for MouseLeftUpGuard {
    fn drop(&mut self) {
        if self.active {
            let up = INPUT {
                r#type: INPUT_MOUSE,
                Anonymous: INPUT_0 {
                    mi: MOUSEINPUT {
                        dwFlags: MOUSEEVENTF_LEFTUP,
                        ..Default::default()
                    },
                },
            };
            unsafe { SendInput(&[up], std::mem::size_of::<INPUT>() as i32) };
            self.active = false;
        }
    }
}

#[cfg(windows)]
pub fn send_key_hold(key: &str, duration_ms: u64, cancel_flag: &AtomicBool) -> Result<(), String> {
    if cancel_flag.load(Ordering::SeqCst) {
        return Err("cancelled".to_string());
    }
    let vk = map_key_name(key).ok_or_else(|| format!("不支持的按键名: {key}"))?;
    let ext = if is_extended_vk(vk) {
        KEYEVENTF_EXTENDEDKEY
    } else {
        Default::default()
    };
    let down = INPUT {
        r#type: INPUT_KEYBOARD,
        Anonymous: INPUT_0 {
            ki: KEYBDINPUT {
                wVk: vk,
                wScan: 0,
                dwFlags: ext,
                time: 0,
                dwExtraInfo: 0,
            },
        },
    };
    let sent = unsafe { SendInput(&[down], std::mem::size_of::<INPUT>() as i32) };
    if sent == 0 {
        return Err("SendInput(key_hold down) 失败".to_string());
    }
    let _release_guard = KeyUpGuard {
        vk,
        ext,
        active: true,
    };

    let capped = duration_ms.clamp(60, 4000);
    let mut elapsed = 0u64;
    while elapsed < capped {
        if cancel_flag.load(Ordering::SeqCst) {
            // Drop guard guarantees KEYEVENTF_KEYUP release before returning cancellation
            return Err("cancelled".to_string());
        }
        let step = 15.min(capped - elapsed);
        std::thread::sleep(std::time::Duration::from_millis(step));
        elapsed += step;
    }
    Ok(())
}

#[cfg(windows)]
fn to_abs_virtual_coords(x: i32, y: i32) -> (i32, i32) {
    unsafe {
        let vx = GetSystemMetrics(SM_XVIRTUALSCREEN);
        let vy = GetSystemMetrics(SM_YVIRTUALSCREEN);
        let vw = GetSystemMetrics(SM_CXVIRTUALSCREEN).max(1);
        let vh = GetSystemMetrics(SM_CYVIRTUALSCREEN).max(1);
        let nx = (((x - vx) as f64) * 65535.0 / ((vw - 1).max(1) as f64)).round() as i32;
        let ny = (((y - vy) as f64) * 65535.0 / ((vh - 1).max(1) as f64)).round() as i32;
        (nx.clamp(0, 65535), ny.clamp(0, 65535))
    }
}

#[cfg(windows)]
pub fn send_mouse_move(x: i32, y: i32) -> Result<(), String> {
    let (ax, ay) = to_abs_virtual_coords(x, y);
    let input = INPUT {
        r#type: INPUT_MOUSE,
        Anonymous: INPUT_0 {
            mi: MOUSEINPUT {
                dx: ax,
                dy: ay,
                mouseData: 0,
                dwFlags: MOUSEEVENTF_MOVE | MOUSEEVENTF_ABSOLUTE | MOUSEEVENTF_VIRTUALDESK,
                time: 0,
                dwExtraInfo: 0,
            },
        },
    };
    let sent = unsafe { SendInput(&[input], std::mem::size_of::<INPUT>() as i32) };
    if sent == 0 {
        return Err("SendInput(mouse_move) 失败".to_string());
    }
    Ok(())
}

/// Smooth human-like quadratic Bézier cursor glide with cubic ease-out,
/// triggering hover states on desktop/web/game UIs naturally.
#[cfg(windows)]
pub fn send_mouse_move_smooth(
    target_x: i32,
    target_y: i32,
    cancel_flag: Option<&AtomicBool>,
) -> Result<(), String> {
    let (sx, sy) = get_cursor_pos();
    let dx = (target_x - sx) as f64;
    let dy = (target_y - sy) as f64;
    let dist = dx.hypot(dy);
    if dist < 10.0 {
        return send_mouse_move(target_x, target_y);
    }

    // Adaptive natural duration: ~75ms for short moves, up to ~150ms for full-screen sweeps
    let duration_ms = ((dist / 16.0).clamp(65.0, 150.0)) as u64;
    let steps = (duration_ms / 8).clamp(8, 20) as usize;
    let step_sleep = std::time::Duration::from_millis((duration_ms / (steps as u64)).max(5));

    // Subtle organic perpendicular arc (<= 24px) so motion feels fluid and avoids rigid straight jumps
    let nx = -dy / dist;
    let ny = dx / dist;
    let arc_sign = if (sx + target_y) % 2 == 0 { 1.0 } else { -1.0 };
    let arc_mag = (dist * 0.045).min(24.0) * arc_sign;
    let ctrl_x = (sx as f64) + dx * 0.5 + nx * arc_mag;
    let ctrl_y = (sy as f64) + dy * 0.5 + ny * arc_mag;

    for i in 1..=steps {
        if let Some(flag) = cancel_flag {
            if flag.load(Ordering::SeqCst) {
                return Ok(());
            }
        }
        let u = (i as f64) / (steps as f64);
        // Cubic ease-out for responsive, natural deceleration onto target
        let t = 1.0 - (1.0 - u).powi(3);
        let one_minus_t = 1.0 - t;
        let px = (one_minus_t * one_minus_t * (sx as f64)
            + 2.0 * one_minus_t * t * ctrl_x
            + t * t * (target_x as f64))
            .round() as i32;
        let py = (one_minus_t * one_minus_t * (sy as f64)
            + 2.0 * one_minus_t * t * ctrl_y
            + t * t * (target_y as f64))
            .round() as i32;
        send_mouse_move(px, py)?;
        if i < steps {
            std::thread::sleep(step_sleep);
        }
    }
    // Brief hover settle so UI hover highlights / game hitboxes register before click
    std::thread::sleep(std::time::Duration::from_millis(22));
    Ok(())
}

#[cfg(windows)]
pub fn send_mouse_click(x: i32, y: i32, right_button: bool, double_click: bool) -> Result<(), String> {
    send_mouse_click_ex(x, y, right_button, double_click, false)
}

/// Extended click supporting `alt_hold` for 3D PC games (Genshin / Wuthering Waves / Star Rail / etc.)
/// where holding Left Alt unlocks & reveals the OS mouse cursor so HUD buttons can be clicked reliably.
#[cfg(windows)]
pub fn send_mouse_click_ex(
    x: i32,
    y: i32,
    right_button: bool,
    double_click: bool,
    alt_hold: bool,
) -> Result<(), String> {
    guarded_click(x,y,right_button,double_click,alt_hold,||true)
}

#[cfg(windows)]
pub fn guarded_click(x:i32,y:i32,right_button:bool,double_click:bool,alt_hold:bool,current:impl Fn()->bool)->Result<(),String>{
    if !current(){return Err("stale_input".into())}
    let _alt_guard = if alt_hold {
        let alt_down = INPUT {
            r#type: INPUT_KEYBOARD,
            Anonymous: INPUT_0 {
                ki: KEYBDINPUT {
                    wVk: VK_LMENU,
                    wScan: 0,
                    dwFlags: Default::default(),
                    time: 0,
                    dwExtraInfo: 0,
                },
            },
        };
        unsafe { SendInput(&[alt_down], std::mem::size_of::<INPUT>() as i32) };
        std::thread::sleep(std::time::Duration::from_millis(95));
        Some(KeyUpGuard {
            vk: VK_LMENU,
            ext: Default::default(),
            active: true,
        })
    } else {
        None
    };

    let click_res = (|| -> Result<(), String> {
        send_mouse_move_smooth(x, y, None)?;
        let (down_flag, up_flag) = if right_button {
            (MOUSEEVENTF_RIGHTDOWN, MOUSEEVENTF_RIGHTUP)
        } else {
            (MOUSEEVENTF_LEFTDOWN, MOUSEEVENTF_LEFTUP)
        };

        let clicks = if double_click { 2 } else { 1 };
        for i in 0..clicks {
            if i > 0 {
                std::thread::sleep(std::time::Duration::from_millis(52));
            }
            if !current(){return Err("stale_input".into())}
            let down = INPUT {
                r#type: INPUT_MOUSE,
                Anonymous: INPUT_0 {
                    mi: MOUSEINPUT {
                        dx: 0,
                        dy: 0,
                        mouseData: 0,
                        dwFlags: down_flag,
                        time: 0,
                        dwExtraInfo: 0,
                    },
                },
            };
            let up = INPUT {
                r#type: INPUT_MOUSE,
                Anonymous: INPUT_0 {
                    mi: MOUSEINPUT {
                        dx: 0,
                        dy: 0,
                        mouseData: 0,
                        dwFlags: up_flag,
                        time: 0,
                        dwExtraInfo: 0,
                    },
                },
            };
            let s1 = unsafe { SendInput(&[down], std::mem::size_of::<INPUT>() as i32) };
            std::thread::sleep(std::time::Duration::from_millis(28));
            let s2 = unsafe { SendInput(&[up], std::mem::size_of::<INPUT>() as i32) };
            if s1 == 0 || s2 == 0 {
                return Err("SendInput(mouse_click) 失败".to_string());
            }
        }
        Ok(())
    })();

    if _alt_guard.is_some() {
        std::thread::sleep(std::time::Duration::from_millis(65));
    }

    click_res
}

#[cfg(windows)]
pub fn send_unicode_text(text: &str) -> Result<(), String> {
    let mut inputs = Vec::new();
    for unit in text.encode_utf16() {
        inputs.push(INPUT {
            r#type: INPUT_KEYBOARD,
            Anonymous: INPUT_0 {
                ki: KEYBDINPUT {
                    wVk: Default::default(),
                    wScan: unit,
                    dwFlags: KEYEVENTF_UNICODE,
                    time: 0,
                    dwExtraInfo: 0,
                },
            },
        });
        inputs.push(INPUT {
            r#type: INPUT_KEYBOARD,
            Anonymous: INPUT_0 {
                ki: KEYBDINPUT {
                    wVk: Default::default(),
                    wScan: unit,
                    dwFlags: KEYEVENTF_UNICODE | KEYEVENTF_KEYUP,
                    time: 0,
                    dwExtraInfo: 0,
                },
            },
        });
    }
    if !inputs.is_empty() {
        let sent = unsafe { SendInput(&inputs, std::mem::size_of::<INPUT>() as i32) };
        if sent == 0 {
            return Err("SendInput(unicode_text) 失败".to_string());
        }
    }
    Ok(())
}

#[cfg(windows)]
pub fn guarded_drag(
    x1: i32,
    y1: i32,
    x2: i32,
    y2: i32,
    cancel_flag: &AtomicBool,
    current: impl Fn() -> bool,
) -> Result<(), String> {
    if cancel_flag.load(Ordering::SeqCst) {
        return Err("cancelled".to_string());
    }
    if !current() {
        return Err("stale_input".to_string());
    }
    send_mouse_move_smooth(x1, y1, Some(cancel_flag))?;
    if cancel_flag.load(Ordering::SeqCst) {
        return Err("cancelled".to_string());
    }
    if !current() {
        return Err("stale_input".to_string());
    }
    let down = INPUT {
        r#type: INPUT_MOUSE,
        Anonymous: INPUT_0 {
            mi: MOUSEINPUT {
                dwFlags: MOUSEEVENTF_LEFTDOWN,
                ..Default::default()
            },
        },
    };
    let sent = unsafe { SendInput(&[down], std::mem::size_of::<INPUT>() as i32) };
    if sent == 0 {
        return Err("SendInput(drag down) 失败".to_string());
    }
    // RAII guard guarantees MOUSEEVENTF_LEFTUP is always sent even on cancel or move error.
    let _up_guard = MouseLeftUpGuard { active: true };
    std::thread::sleep(std::time::Duration::from_millis(45));
    if cancel_flag.load(Ordering::SeqCst) {
        return Err("cancelled".to_string());
    }
    send_mouse_move_smooth(x2, y2, Some(cancel_flag))?;
    if cancel_flag.load(Ordering::SeqCst) {
        return Err("cancelled".to_string());
    }
    std::thread::sleep(std::time::Duration::from_millis(45));
    Ok(())
}

#[cfg(windows)]
#[allow(dead_code)]
pub fn send_mouse_drag(x1: i32, y1: i32, x2: i32, y2: i32) -> Result<(), String> {
    let never = AtomicBool::new(false);
    guarded_drag(x1, y1, x2, y2, &never, || true)
}

#[cfg(windows)]
pub fn send_mouse_scroll(x: i32, y: i32, delta: i32) -> Result<(), String> {
    send_mouse_move_smooth(x, y, None)?;
    let wheel = INPUT {
        r#type: INPUT_MOUSE,
        Anonymous: INPUT_0 {
            mi: MOUSEINPUT {
                mouseData: (delta * 120) as u32,
                dwFlags: MOUSEEVENTF_WHEEL,
                ..Default::default()
            },
        },
    };
    let sent = unsafe { SendInput(&[wheel], std::mem::size_of::<INPUT>() as i32) };
    if sent == 0 {
        return Err("SendInput(scroll) 失败".to_string());
    }
    Ok(())
}

#[cfg(windows)]
fn map_key_name(name: &str) -> Option<VIRTUAL_KEY> {
    let lower = name.trim().to_lowercase();
    match lower.as_str() {
        "ctrl" | "control" => Some(VK_CONTROL),
        "alt" | "menu" => Some(VK_MENU),
        "shift" => Some(VK_SHIFT),
        "win" | "meta" | "super" | "cmd" => Some(VK_LWIN),
        "enter" | "return" => Some(VK_RETURN),
        "esc" | "escape" => Some(VK_ESCAPE),
        "tab" => Some(VK_TAB),
        "space" => Some(VK_SPACE),
        "backspace" | "back" => Some(VK_BACK),
        "delete" | "del" => Some(VK_DELETE),
        "up" => Some(VK_UP),
        "down" => Some(VK_DOWN),
        "left" => Some(VK_LEFT),
        "right" => Some(VK_RIGHT),
        "home" => Some(VK_HOME),
        "end" => Some(VK_END),
        "pageup" | "pgup" => Some(VK_PRIOR),
        "pagedown" | "pgdn" => Some(VK_NEXT),
        "f1" => Some(VK_F1),
        "f2" => Some(VK_F2),
        "f3" => Some(VK_F3),
        "f4" => Some(VK_F4),
        "f5" => Some(VK_F5),
        "f6" => Some(VK_F6),
        "f7" => Some(VK_F7),
        "f8" => Some(VK_F8),
        "f9" => Some(VK_F9),
        "f10" => Some(VK_F10),
        "f11" => Some(VK_F11),
        "f12" => Some(VK_F12),
        s if s.len() == 1 => {
            let b = s.as_bytes()[0].to_ascii_uppercase();
            if b.is_ascii_alphanumeric() {
                Some(VIRTUAL_KEY(b as u16))
            } else {
                None
            }
        }
        _ => None,
    }
}

#[cfg(windows)]
fn is_extended_vk(vk: VIRTUAL_KEY) -> bool {
    matches!(
        vk,
        VK_LWIN | VK_DELETE | VK_HOME | VK_END | VK_PRIOR | VK_NEXT | VK_LEFT | VK_RIGHT | VK_UP | VK_DOWN
    )
}

#[cfg(windows)]
pub fn send_hotkey(keys: &[String]) -> Result<(), String> {
    let never = AtomicBool::new(false);
    send_hotkey_guarded(keys, &never)
}

#[cfg(windows)]
pub fn send_hotkey_guarded(keys: &[String], cancel_flag: &AtomicBool) -> Result<(), String> {
    if cancel_flag.load(Ordering::SeqCst) {
        return Err("cancelled".to_string());
    }
    let mut vks = Vec::new();
    for k in keys {
        if let Some(vk) = map_key_name(k) {
            vks.push(vk);
        } else {
            return Err(format!("不支持的按键名: {k}"));
        }
    }
    if vks.is_empty() {
        return Ok(());
    }

    let mut guards: Vec<KeyUpGuard> = Vec::with_capacity(vks.len());
    for (idx, &vk) in vks.iter().enumerate() {
        if cancel_flag.load(Ordering::SeqCst) {
            // Dropping `guards` releases all already-pressed keys in reverse order.
            return Err("cancelled".to_string());
        }
        let ext = if is_extended_vk(vk) {
            KEYEVENTF_EXTENDEDKEY
        } else {
            Default::default()
        };
        let input = INPUT {
            r#type: INPUT_KEYBOARD,
            Anonymous: INPUT_0 {
                ki: KEYBDINPUT {
                    wVk: vk,
                    wScan: 0,
                    dwFlags: ext,
                    time: 0,
                    dwExtraInfo: 0,
                },
            },
        };
        let sent = unsafe { SendInput(&[input], std::mem::size_of::<INPUT>() as i32) };
        if sent == 0 {
            return Err("SendInput(hotkey down) 失败".to_string());
        }
        guards.push(KeyUpGuard {
            vk,
            ext,
            active: true,
        });
        if idx + 1 < vks.len() {
            std::thread::sleep(std::time::Duration::from_millis(30));
        }
    }

    std::thread::sleep(std::time::Duration::from_millis(30));
    while let Some(mut g) = guards.pop() {
        let up = INPUT {
            r#type: INPUT_KEYBOARD,
            Anonymous: INPUT_0 {
                ki: KEYBDINPUT {
                    wVk: g.vk,
                    wScan: 0,
                    dwFlags: KEYEVENTF_KEYUP | g.ext,
                    time: 0,
                    dwExtraInfo: 0,
                },
            },
        };
        g.active = false;
        let sent = unsafe { SendInput(&[up], std::mem::size_of::<INPUT>() as i32) };
        if sent == 0 {
            return Err("SendInput(hotkey up) 失败".to_string());
        }
        std::thread::sleep(std::time::Duration::from_millis(15));
    }
    Ok(())
}

#[cfg(windows)]
unsafe extern "system" fn keyboard_hook_proc(
    code: i32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    if code >= 0 && (wparam.0 as u32 == WM_KEYDOWN || wparam.0 as u32 == WM_SYSKEYDOWN) {
        let kb = &*(lparam.0 as *const KBDLLHOOKSTRUCT);
        let vk = kb.vkCode as u16;

        // Double-Esc detection (passes single Esc through normally)
        if vk == VK_ESCAPE.0 && HOOK_DOUBLE_ESC_ENABLED.load(Ordering::Relaxed) {
            let now = now_ms();
            let prev = LAST_ESC_MS.swap(now, Ordering::Relaxed);
            if now.saturating_sub(prev) <= 420 {
                LAST_ESC_MS.store(0, Ordering::Relaxed);
                if let Some(tx) = HOOK_SENDER.get() {
                    let _ = tx.send(HookSignal {
                        kind: "double_esc".to_string(),
                        detail: "检测到双击 Esc，已触发最高优先级急停".to_string(),
                    });
                }
            }
        }

        // Alt + Space global wake / toggle shortcut
        if vk == VK_SPACE.0 {
            let alt_down = (GetAsyncKeyState(VK_MENU.0 as i32) as u16 & 0x8000) != 0
                || (GetAsyncKeyState(VK_LMENU.0 as i32) as u16 & 0x8000) != 0
                || (GetAsyncKeyState(VK_RMENU.0 as i32) as u16 & 0x8000) != 0;
            if alt_down {
                let now = now_ms();
                let prev = LAST_WAKE_MS.load(Ordering::Relaxed);
                if now.saturating_sub(prev) > 350 {
                    LAST_WAKE_MS.store(now, Ordering::Relaxed);
                    if let Some(tx) = HOOK_SENDER.get() {
                        let _ = tx.send(HookSignal {
                            kind: "wake_shortcut".to_string(),
                            detail: "Alt + Space 切换实时控制状态".to_string(),
                        });
                    }
                }
            }
        }
    }
    CallNextHookEx(None, code, wparam, lparam)
}

#[cfg(windows)]
unsafe extern "system" fn mouse_hook_proc(code: i32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    if code >= 0
        && wparam.0 as u32 == WM_MOUSEMOVE
        && HOOK_AI_ACTIVE.load(Ordering::Relaxed)
        && HOOK_MOUSE_OVERRIDE_ENABLED.load(Ordering::Relaxed)
    {
        let ms = &*(lparam.0 as *const MSLLHOOKSTRUCT);
        // Ignore AI's own injected SendInput mouse moves
        let is_injected = (ms.flags & LLMHF_INJECTED) != 0;
        if !is_injected {
            let prev_x = LAST_PHYS_X.load(Ordering::Relaxed);
            let prev_y = LAST_PHYS_Y.load(Ordering::Relaxed);
            if prev_x == i32::MIN {
                LAST_PHYS_X.store(ms.pt.x, Ordering::Relaxed);
                LAST_PHYS_Y.store(ms.pt.y, Ordering::Relaxed);
            } else {
                let dx = (ms.pt.x - prev_x).abs();
                let dy = (ms.pt.y - prev_y).abs();
                if dx + dy >= 36 {
                    HOOK_AI_ACTIVE.store(false, Ordering::Relaxed);
                    LAST_PHYS_X.store(i32::MIN, Ordering::Relaxed);
                    LAST_PHYS_Y.store(i32::MIN, Ordering::Relaxed);
                    if let Some(tx) = HOOK_SENDER.get() {
                        let _ = tx.send(HookSignal {
                            kind: "physical_mouse_override".to_string(),
                            detail: "检测到物理鼠标大幅移动，已自动交还控制权".to_string(),
                        });
                    }
                }
            }
        }
    }
    CallNextHookEx(None, code, wparam, lparam)
}

#[cfg(windows)]
pub fn start_global_hooks(app: AppHandle, on_signal: impl Fn(&AppHandle, HookSignal) + Send + 'static) {
    let (tx, rx) = std::sync::mpsc::channel::<HookSignal>();
    if HOOK_SENDER.set(tx).is_err() {
        return;
    }

    // Signal dispatcher thread
    let app_clone = app.clone();
    std::thread::spawn(move || {
        while let Ok(sig) = rx.recv() {
            let _ = app_clone.emit("hook-signal", &sig);
            on_signal(&app_clone, sig);
        }
    });

    // Dedicated Win32 message loop thread for WH_KEYBOARD_LL & WH_MOUSE_LL
    std::thread::spawn(move || unsafe {
        let hmod = GetModuleHandleW(None).unwrap_or_default();
        let kb_hook = SetWindowsHookExW(WH_KEYBOARD_LL, Some(keyboard_hook_proc), hmod, 0);
        let ms_hook = SetWindowsHookExW(WH_MOUSE_LL, Some(mouse_hook_proc), hmod, 0);

        let mut msg = MSG::default();
        while GetMessageW(&mut msg, HWND::default(), 0, 0).as_bool() {
            let _ = TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }

        if let Ok(h) = kb_hook {
            let _ = UnhookWindowsHookEx(h);
        }
        if let Ok(h) = ms_hook {
            let _ = UnhookWindowsHookEx(h);
        }
    });
}

/// Holds a process-wide Windows named mutex for single-instance enforcement.
#[cfg(windows)]
pub struct SingleInstanceGuard {
    handle: isize,
}

#[cfg(windows)]
impl Drop for SingleInstanceGuard {
    fn drop(&mut self) {
        if self.handle != 0 {
            unsafe {
                let _ = CloseHandle(HANDLE(self.handle as *mut core::ffi::c_void));
            }
            self.handle = 0;
        }
    }
}

#[cfg(windows)]
impl SingleInstanceGuard {
    pub fn try_acquire_named(name: &str) -> Option<Self> {
        use windows::Win32::Foundation::{GetLastError, ERROR_ALREADY_EXISTS};
        use windows::Win32::System::Threading::CreateMutexW;

        let wide: Vec<u16> = name.encode_utf16().chain(std::iter::once(0)).collect();
        unsafe {
            match CreateMutexW(None, false, PCWSTR(wide.as_ptr())) {
                Ok(handle) => {
                    if GetLastError() == ERROR_ALREADY_EXISTS {
                        let _ = CloseHandle(handle);
                        None
                    } else {
                        Some(Self {
                            handle: handle.0 as isize,
                        })
                    }
                }
                Err(_) => None,
            }
        }
    }
}

#[cfg(not(windows))]
pub struct SingleInstanceGuard;

#[cfg(not(windows))]
impl SingleInstanceGuard {
    pub fn try_acquire_named(_name: &str) -> Option<Self> {
        Some(Self)
    }
}

const SINGLE_INSTANCE_MUTEX_NAME: &str = r"Local\LiteSkydive_SingleInstance_v1";
static SINGLE_INSTANCE_LOCK: std::sync::Mutex<Option<SingleInstanceGuard>> =
    std::sync::Mutex::new(None);

/// Acquires the process-wide single-instance mutex with an optional short retry window
/// so an admin relaunch (`restart_as_admin`) can cleanly hand off to the new elevated process.
pub fn acquire_single_instance_with_retry(wait_ms: u64) -> bool {
    let mut slot = SINGLE_INSTANCE_LOCK
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    if slot.is_some() {
        return true;
    }
    let deadline = Instant::now() + std::time::Duration::from_millis(wait_ms);
    loop {
        if let Some(guard) = SingleInstanceGuard::try_acquire_named(SINGLE_INSTANCE_MUTEX_NAME) {
            *slot = Some(guard);
            return true;
        }
        if Instant::now() >= deadline {
            return false;
        }
        std::thread::sleep(std::time::Duration::from_millis(100));
    }
}

/// Releases the single-instance mutex (e.g., immediately before spawning an elevated relaunch).
pub fn release_single_instance_guard() {
    let mut slot = SINGLE_INSTANCE_LOCK
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    *slot = None;
}

/// Computes an isolated WebView2 user data folder path separated by privilege level
/// (standard user vs elevated Administrator) to prevent `HRESULT(0x800700AA)` cross-integrity locks.
pub fn webview2_user_data_folder_path(
    local_app_data: &std::path::Path,
    elevated: bool,
) -> std::path::PathBuf {
    let profile = if elevated {
        "webview-admin"
    } else {
        "webview-standard"
    };
    local_app_data.join("com.liteskydive.desktop").join(profile)
}

/// Configures `WEBVIEW2_USER_DATA_FOLDER` before Tauri initializes WebView2, unless the caller
/// has explicitly supplied an override via environment variable.
pub fn configure_isolated_webview2_user_data_folder() -> Option<std::path::PathBuf> {
    if std::env::var_os("WEBVIEW2_USER_DATA_FOLDER")
        .is_some_and(|v| !v.is_empty())
    {
        return std::env::var_os("WEBVIEW2_USER_DATA_FOLDER").map(std::path::PathBuf::from);
    }
    let base = std::env::var_os("LOCALAPPDATA")
        .or_else(|| std::env::var_os("APPDATA"))
        .map(std::path::PathBuf::from)?;
    let dir = webview2_user_data_folder_path(&base, is_current_process_elevated());
    let _ = std::fs::create_dir_all(&dir);
    std::env::set_var("WEBVIEW2_USER_DATA_FOLDER", &dir);
    Some(dir)
}

/// Verified process identity used to guard any authorized process termination
/// against PID reuse or same-name executables running from different paths.
#[cfg(test)]
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProcessIdentity {
    pub pid: u32,
    pub exe_path: String,
    pub start_time_100ns: u64,
}

#[cfg(test)]
pub fn verify_process_identity(expected: &ProcessIdentity, live: &ProcessIdentity) -> bool {
    expected.pid > 0
        && expected.pid == live.pid
        && expected.start_time_100ns > 0
        && expected.start_time_100ns == live.start_time_100ns
        && !expected.exe_path.trim().is_empty()
        && expected.exe_path.trim().eq_ignore_ascii_case(live.exe_path.trim())
}

#[cfg(test)]
mod tests {
    use super::{
        foreground_summary, verify_process_identity, webview2_user_data_folder_path,
        ProcessIdentity, SingleInstanceGuard,
    };

    #[test]
    fn planning_context_is_foreground_only() {
        let summary = foreground_summary();
        assert!(summary.starts_with("\n前台窗口"));
        assert!(!summary.contains("任务栏固定应用:"));
    }

    #[test]
    fn single_instance_mutex_blocks_second_concurrent_holder_and_recovers_after_drop() {
        let name = format!(
            r"Local\LiteSkydive_TestMutex_{}_{}",
            std::process::id(),
            crate::lifecycle::next_id()
        );
        let first = SingleInstanceGuard::try_acquire_named(&name);
        assert!(first.is_some(), "first instance must acquire mutex");
        let second = SingleInstanceGuard::try_acquire_named(&name);
        assert!(second.is_none(), "second concurrent instance must be rejected");
        drop(first);
        let third = SingleInstanceGuard::try_acquire_named(&name);
        assert!(third.is_some(), "mutex must be re-acquirable after clean drop");
    }

    #[test]
    fn webview2_user_data_folder_isolates_elevated_and_standard_profiles() {
        let base = std::path::Path::new(r"C:\Users\Test\AppData\Local");
        let standard = webview2_user_data_folder_path(base, false);
        let elevated = webview2_user_data_folder_path(base, true);
        assert_ne!(standard, elevated);
        assert!(standard.ends_with(std::path::Path::new("com.liteskydive.desktop").join("webview-standard")));
        assert!(elevated.ends_with(std::path::Path::new("com.liteskydive.desktop").join("webview-admin")));
    }

    #[test]
    fn process_identity_rejects_pid_reuse_and_path_mismatch() {
        let a = ProcessIdentity {
            pid: 4242,
            exe_path: r"D:\Games\ZenlessZoneZero\ZenlessZoneZero.exe".into(),
            start_time_100ns: 133700000000,
        };
        assert!(verify_process_identity(&a, &a));
        assert!(!verify_process_identity(
            &a,
            &ProcessIdentity {
                start_time_100ns: 133700000999,
                ..a.clone()
            }
        ));
        assert!(!verify_process_identity(
            &a,
            &ProcessIdentity {
                exe_path: r"C:\Temp\ZenlessZoneZero.exe".into(),
                ..a.clone()
            }
        ));
    }
}
