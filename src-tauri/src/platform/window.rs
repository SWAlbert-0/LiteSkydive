use crate::platform::privilege::WindowRect;

/// Excludes or includes a window from Windows screen capture (`WDA_EXCLUDEFROMCAPTURE`).
#[cfg(windows)]
pub fn set_exclude_from_capture(hwnd_raw: isize, exclude: bool) -> Result<(), String> {
    use windows::Win32::Foundation::HWND;
    use windows::Win32::UI::WindowsAndMessaging::{
        SetWindowDisplayAffinity, WDA_EXCLUDEFROMCAPTURE, WDA_NONE,
    };

    let hwnd = HWND(hwnd_raw as *mut _);
    let affinity = if exclude {
        WDA_EXCLUDEFROMCAPTURE
    } else {
        WDA_NONE
    };
    unsafe {
        SetWindowDisplayAffinity(hwnd, affinity)
            .map_err(|e| format!("设置窗口截屏排除失败: {e}"))
    }
}

#[cfg(not(windows))]
pub fn set_exclude_from_capture(_hwnd_raw: isize, _exclude: bool) -> Result<(), String> {
    Ok(())
}

/// Makes the Overlay window completely click-through, non-activating, and hidden from Alt-Tab.
#[cfg(windows)]
pub fn set_overlay_click_through(hwnd_raw: isize) -> Result<(), String> {
    use windows::Win32::Foundation::HWND;
    use windows::Win32::UI::WindowsAndMessaging::{
        GetWindowLongPtrW, SetWindowLongPtrW, SetWindowPos, GWL_EXSTYLE, SWP_FRAMECHANGED,
        SWP_NOACTIVATE, SWP_NOMOVE, SWP_NOSIZE, SWP_NOZORDER, WS_EX_LAYERED, WS_EX_NOACTIVATE,
        WS_EX_TOOLWINDOW, WS_EX_TRANSPARENT,
    };

    let hwnd = HWND(hwnd_raw as *mut _);
    unsafe {
        let ex_style = GetWindowLongPtrW(hwnd, GWL_EXSTYLE);
        let next = ex_style
            | (WS_EX_TRANSPARENT.0 as isize)
            | (WS_EX_LAYERED.0 as isize)
            | (WS_EX_NOACTIVATE.0 as isize)
            | (WS_EX_TOOLWINDOW.0 as isize);
        SetWindowLongPtrW(hwnd, GWL_EXSTYLE, next);
        let applied = GetWindowLongPtrW(hwnd, GWL_EXSTYLE);
        let required = (WS_EX_TRANSPARENT.0 as isize) | (WS_EX_NOACTIVATE.0 as isize);
        if (applied & required) != required {
            return Err("设置覆盖层鼠标穿透样式失败（WS_EX_TRANSPARENT/NOACTIVATE 未生效）".to_string());
        }
        let _ = SetWindowPos(
            hwnd,
            HWND::default(),
            0,
            0,
            0,
            0,
            SWP_NOMOVE | SWP_NOSIZE | SWP_NOZORDER | SWP_NOACTIVATE | SWP_FRAMECHANGED,
        );
    }
    Ok(())
}

#[cfg(not(windows))]
pub fn set_overlay_click_through(_hwnd_raw: isize) -> Result<(), String> {
    Ok(())
}

/// Shows a window without activating it or stealing keyboard focus (`SW_SHOWNOACTIVATE`),
/// keeping it topmost. Essential for the full-screen transparent Overlay.
#[cfg(windows)]
pub fn show_window_topmost_no_activate(hwnd_raw: isize) {
    use windows::Win32::Foundation::HWND;
    use windows::Win32::UI::WindowsAndMessaging::{
        SetWindowPos, HWND_TOPMOST, SWP_NOACTIVATE, SWP_NOMOVE, SWP_NOSIZE, SWP_SHOWWINDOW,
    };

    let hwnd = HWND(hwnd_raw as *mut _);
    unsafe {
        let _ = SetWindowPos(
            hwnd,
            HWND_TOPMOST,
            0,
            0,
            0,
            0,
            SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE | SWP_SHOWWINDOW,
        );
    }
}

#[cfg(not(windows))]
pub fn show_window_topmost_no_activate(_hwnd_raw: isize) {}

/// Hides a window directly via Win32 `ShowWindow(SW_HIDE)` so windows shown via
/// `show_window_topmost_no_activate` always hide reliably regardless of framework cache.
#[cfg(windows)]
pub fn hide_window_native(hwnd_raw: isize) {
    use windows::Win32::Foundation::HWND;
    use windows::Win32::UI::WindowsAndMessaging::{ShowWindow, SW_HIDE};

    let hwnd = HWND(hwnd_raw as *mut _);
    unsafe {
        let _ = ShowWindow(hwnd, SW_HIDE);
    }
}

#[cfg(not(windows))]
pub fn hide_window_native(_hwnd_raw: isize) {}

/// Raises the floating Pill window above the Overlay in z-order without stealing focus.
#[cfg(windows)]
pub fn raise_pill_topmost(hwnd_raw: isize) {
    use windows::Win32::Foundation::HWND;
    use windows::Win32::UI::WindowsAndMessaging::{
        SetWindowPos, HWND_TOPMOST, SWP_NOACTIVATE, SWP_NOMOVE, SWP_NOSIZE,
    };

    let hwnd = HWND(hwnd_raw as *mut _);
    unsafe {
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
pub fn raise_pill_topmost(_hwnd_raw: isize) {}

/// Applies tool-window style to the floating pill so it stays out of Alt-Tab.
#[cfg(windows)]
pub fn set_pill_tool_style(hwnd_raw: isize) {
    use windows::Win32::Foundation::HWND;
    use windows::Win32::UI::WindowsAndMessaging::{
        GetWindowLongPtrW, SetWindowLongPtrW, GWL_EXSTYLE, WS_EX_TOOLWINDOW,
    };
    let hwnd = HWND(hwnd_raw as *mut _);
    unsafe {
        let ex_style = GetWindowLongPtrW(hwnd, GWL_EXSTYLE);
        SetWindowLongPtrW(hwnd, GWL_EXSTYLE, ex_style | (WS_EX_TOOLWINDOW.0 as isize));
    }
}

#[cfg(not(windows))]
pub fn set_pill_tool_style(_hwnd_raw: isize) {}

/// Starts native Win32 caption dragging so the floating pill drags immediately on first grab.
#[cfg(windows)]
pub fn start_native_drag(hwnd_raw: isize) -> Result<(), String> {
    use windows::Win32::Foundation::{HWND, LPARAM, WPARAM};
    use windows::Win32::UI::Input::KeyboardAndMouse::ReleaseCapture;
    use windows::Win32::UI::WindowsAndMessaging::{SendMessageW, HTCAPTION, WM_NCLBUTTONDOWN};

    let hwnd = HWND(hwnd_raw as *mut _);
    unsafe {
        let _ = ReleaseCapture();
        SendMessageW(hwnd, WM_NCLBUTTONDOWN, WPARAM(HTCAPTION as usize), LPARAM(0));
    }
    Ok(())
}

#[cfg(not(windows))]
pub fn start_native_drag(_hwnd_raw: isize) -> Result<(), String> {
    Ok(())
}

/// Starts native Win32 edge/corner resizing for frameless transparent windows (e.g. Answer Card).
#[cfg(windows)]
pub fn start_native_resize(hwnd_raw: isize, direction: &str) -> Result<(), String> {
    use windows::Win32::Foundation::{HWND, LPARAM, WPARAM};
    use windows::Win32::UI::Input::KeyboardAndMouse::ReleaseCapture;
    use windows::Win32::UI::WindowsAndMessaging::{
        SendMessageW, HTBOTTOM, HTBOTTOMLEFT, HTBOTTOMRIGHT, HTLEFT, HTRIGHT, HTTOP, HTTOPLEFT,
        HTTOPRIGHT, WM_NCLBUTTONDOWN,
    };

    let hit = match direction.trim().to_ascii_lowercase().as_str() {
        "n" | "north" | "top" => HTTOP,
        "s" | "south" | "bottom" => HTBOTTOM,
        "w" | "west" | "left" => HTLEFT,
        "e" | "east" | "right" => HTRIGHT,
        "nw" | "northwest" | "top-left" => HTTOPLEFT,
        "ne" | "northeast" | "top-right" => HTTOPRIGHT,
        "sw" | "southwest" | "bottom-left" => HTBOTTOMLEFT,
        "se" | "southeast" | "bottom-right" => HTBOTTOMRIGHT,
        other => return Err(format!("不支持的缩放方向: {other}")),
    };

    let hwnd = HWND(hwnd_raw as *mut _);
    unsafe {
        let _ = ReleaseCapture();
        SendMessageW(hwnd, WM_NCLBUTTONDOWN, WPARAM(hit as usize), LPARAM(0));
    }
    Ok(())
}

#[cfg(not(windows))]
pub fn start_native_resize(_hwnd_raw: isize, _direction: &str) -> Result<(), String> {
    Ok(())
}

/// Reads a window's physical bounding rectangle.
#[cfg(windows)]
pub fn get_window_rect(hwnd_raw: isize) -> Option<WindowRect> {
    use windows::Win32::Foundation::{HWND, RECT};
    use windows::Win32::UI::WindowsAndMessaging::GetWindowRect;

    let hwnd = HWND(hwnd_raw as *mut _);
    let mut r = RECT::default();
    unsafe {
        if GetWindowRect(hwnd, &mut r).is_ok() {
            Some(WindowRect {
                x: r.left,
                y: r.top,
                width: r.right - r.left,
                height: r.bottom - r.top,
            })
        } else {
            None
        }
    }
}

#[cfg(not(windows))]
pub fn get_window_rect(_hwnd_raw: isize) -> Option<WindowRect> {
    None
}

/// Checks if a target physical coordinate falls inside the floating pill rectangle (with padding)
/// and teleports the pill to the opposite side of the monitor if so.
/// Returns `true` if the pill was moved.
#[cfg(windows)]
pub fn avoid_pill_if_needed(
    pill_hwnd_raw: isize,
    target_x: i32,
    target_y: i32,
    monitor: &WindowRect,
) -> bool {
    use windows::Win32::Foundation::HWND;
    use windows::Win32::UI::WindowsAndMessaging::{
        SetWindowPos, SWP_NOACTIVATE, SWP_NOSIZE, SWP_NOZORDER,
    };

    let Some(pill) = get_window_rect(pill_hwnd_raw) else {
        return false;
    };

    let pad = 16;
    let hits_pill = target_x >= pill.x - pad
        && target_x <= pill.x + pill.width + pad
        && target_y >= pill.y - pad
        && target_y <= pill.y + pill.height + pad;

    if !hits_pill {
        return false;
    }

    // Move pill cleanly to the opposite vertical half (top <-> bottom above taskbar).
    let monitor_mid_y = monitor.y + monitor.height / 2;
    let margin_y = 24;
    let taskbar_margin = 92;
    let new_y = if pill.y < monitor_mid_y {
        (monitor.y + monitor.height - pill.height - taskbar_margin).max(monitor.y + margin_y)
    } else {
        monitor.y + margin_y
    };

    let new_x = pill
        .x
        .clamp(monitor.x + 16, (monitor.x + monitor.width - pill.width - 16).max(monitor.x + 16));

    let hwnd = HWND(pill_hwnd_raw as *mut _);
    unsafe {
        let _ = SetWindowPos(
            hwnd,
            HWND::default(),
            new_x,
            new_y,
            0,
            0,
            SWP_NOSIZE | SWP_NOZORDER | SWP_NOACTIVATE,
        );
    }
    true
}

#[cfg(not(windows))]
pub fn avoid_pill_if_needed(
    _pill_hwnd_raw: isize,
    _target_x: i32,
    _target_y: i32,
    _monitor: &WindowRect,
) -> bool {
    false
}
