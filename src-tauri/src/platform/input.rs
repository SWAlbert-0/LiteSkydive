use serde::{Deserialize, Serialize};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Mutex, OnceLock};
use std::thread;
use std::time::{Duration, Instant};

use crate::platform::capture::MonitorInfo;

/// Unique 32-bit extra-info tag attached to every AI-injected `SendInput` event so low-level hooks
/// deterministically separate AI actions from human physical input.
/// Must fit in 32 bits because Windows `win32k` truncates `MOUSEINPUT.dwExtraInfo` to 32 bits
/// when delivering to `WH_MOUSE_LL` (`MSLLHOOKSTRUCT.dwExtraInfo`).
pub const AI_INJECTED_EXTRA_INFO: usize = 0x534B_4456;

static TRAIL_ID_SEQ: AtomicU64 = AtomicU64::new(1);
static HELD_KEYS: OnceLock<Mutex<Vec<u16>>> = OnceLock::new();

fn held_keys() -> &'static Mutex<Vec<u16>> {
    HELD_KEYS.get_or_init(|| Mutex::new(Vec::new()))
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CursorTrail {
    pub id: u64,
    pub from_x: f64,
    pub from_y: f64,
    pub ctrl_x: f64,
    pub ctrl_y: f64,
    pub to_x: f64,
    pub to_y: f64,
    pub duration_ms: u64,
}

/// Converts normalized `0..1000` coordinates on `monitor` into physical virtual-screen pixels.
pub fn normalized_to_physical(monitor: &MonitorInfo, nx: f64, ny: f64) -> (i32, i32) {
    let cx = nx.clamp(0.0, 1000.0);
    let cy = ny.clamp(0.0, 1000.0);
    let px = monitor.x + ((cx / 1000.0) * (monitor.width.saturating_sub(1).max(0) as f64)).round() as i32;
    let py = monitor.y + ((cy / 1000.0) * (monitor.height.saturating_sub(1).max(0) as f64)).round() as i32;
    (px, py)
}

#[cfg(windows)]
pub fn get_cursor_pos() -> (i32, i32) {
    use windows::Win32::Foundation::POINT;
    use windows::Win32::UI::WindowsAndMessaging::GetCursorPos;

    let mut pt = POINT::default();
    unsafe {
        let _ = GetCursorPos(&mut pt);
    }
    (pt.x, pt.y)
}

#[cfg(not(windows))]
pub fn get_cursor_pos() -> (i32, i32) {
    (0, 0)
}

fn minimum_jerk(u: f64) -> f64 {
    let c = u.clamp(0.0, 1.0);
    c * c * c * (10.0 + c * (-15.0 + 6.0 * c))
}

#[cfg(windows)]
fn send_mouse_abs_pixel(px: i32, py: i32, extra_flags: u32, mouse_data: u32) -> Result<(), String> {
    use std::mem::size_of;
    use windows::Win32::UI::Input::KeyboardAndMouse::{
        SendInput, INPUT, INPUT_0, INPUT_MOUSE, MOUSEEVENTF_ABSOLUTE, MOUSEEVENTF_MOVE,
        MOUSEEVENTF_VIRTUALDESK, MOUSEINPUT, MOUSE_EVENT_FLAGS,
    };
    use windows::Win32::UI::WindowsAndMessaging::{
        GetSystemMetrics, SM_CXVIRTUALSCREEN, SM_CYVIRTUALSCREEN, SM_XVIRTUALSCREEN,
        SM_YVIRTUALSCREEN,
    };

    unsafe {
        let vx = GetSystemMetrics(SM_XVIRTUALSCREEN);
        let vy = GetSystemMetrics(SM_YVIRTUALSCREEN);
        let vw = GetSystemMetrics(SM_CXVIRTUALSCREEN).max(1);
        let vh = GetSystemMetrics(SM_CYVIRTUALSCREEN).max(1);

        let dx = (((px - vx) as f64) * 65535.0 / ((vw - 1).max(1) as f64))
            .round()
            .clamp(0.0, 65535.0) as i32;
        let dy = (((py - vy) as f64) * 65535.0 / ((vh - 1).max(1) as f64))
            .round()
            .clamp(0.0, 65535.0) as i32;

        let flags = MOUSEEVENTF_MOVE | MOUSEEVENTF_ABSOLUTE | MOUSEEVENTF_VIRTUALDESK | MOUSE_EVENT_FLAGS(extra_flags);
        let input = INPUT {
            r#type: INPUT_MOUSE,
            Anonymous: INPUT_0 {
                mi: MOUSEINPUT {
                    dx,
                    dy,
                    mouseData: mouse_data,
                    dwFlags: flags,
                    time: 0,
                    dwExtraInfo: AI_INJECTED_EXTRA_INFO,
                },
            },
        };
        let sent = SendInput(&[input], size_of::<INPUT>() as i32);
        if sent == 0 {
            return Err("SendInput 鼠标注入被系统拦截（可能遇到管理员窗口 UIPI 限制）".to_string());
        }
    }
    Ok(())
}

#[cfg(not(windows))]
fn send_mouse_abs_pixel(_px: i32, _py: i32, _extra_flags: u32, _mouse_data: u32) -> Result<(), String> {
    Ok(())
}

/// Pre-computed mouse trajectory plan shared between physical `SendInput` and the Overlay cursor,
/// guaranteeing single-clock dual-driven synchronization.
#[derive(Debug, Clone)]
pub struct MovePlan {
    pub trail: CursorTrail,
    pub start_px: i32,
    pub start_py: i32,
    pub ctrl_px: f64,
    pub ctrl_py: f64,
    pub end_px: i32,
    pub end_py: i32,
    pub duration_ms: u64,
}

/// Builds a deterministic Minimum-Jerk quadratic Bezier trajectory plan.
pub fn plan_mouse_move(
    monitor: &MonitorInfo,
    target_px: i32,
    target_py: i32,
    duration_override_ms: Option<u64>,
) -> MovePlan {
    let (start_px, start_py) = get_cursor_pos();
    let dx = (target_px - start_px) as f64;
    let dy = (target_py - start_py) as f64;
    let dist = (dx * dx + dy * dy).sqrt();

    let duration_ms = duration_override_ms.unwrap_or_else(|| {
        if dist < 8.0 {
            0
        } else {
            ((dist / 2.6).clamp(110.0, 290.0)) as u64
        }
    });

    let mid_x = (start_px as f64 + target_px as f64) * 0.5;
    let mid_y = (start_py as f64 + target_py as f64) * 0.5;
    let arc = (dist * 0.08).clamp(0.0, 42.0);
    let (nx, ny) = if dist > 1.0 { (-dy / dist, dx / dist) } else { (0.0, 0.0) };
    let ctrl_px = mid_x + nx * arc;
    let ctrl_py = mid_y + ny * arc;

    MovePlan {
        trail: CursorTrail {
            id: TRAIL_ID_SEQ.fetch_add(1, Ordering::Relaxed),
            from_x: (start_px - monitor.x) as f64,
            from_y: (start_py - monitor.y) as f64,
            ctrl_x: ctrl_px - (monitor.x as f64),
            ctrl_y: ctrl_py - (monitor.y as f64),
            to_x: (target_px - monitor.x) as f64,
            to_y: (target_py - monitor.y) as f64,
            duration_ms,
        },
        start_px,
        start_py,
        ctrl_px,
        ctrl_py,
        end_px: target_px,
        end_py: target_py,
        duration_ms,
    }
}

/// Executes physical `SendInput` steps strictly following `plan` and its wall-clock duration.
pub fn run_mouse_move_plan<F>(plan: &MovePlan, is_cancelled: F) -> Result<(), String>
where
    F: Fn() -> bool,
{
    if plan.duration_ms == 0 {
        if is_cancelled() {
            return Err("动作已取消".to_string());
        }
        return send_mouse_abs_pixel(plan.end_px, plan.end_py, 0, 0);
    }

    let steps = ((plan.duration_ms / 10).clamp(8, 32)) as usize;
    let started = Instant::now();
    for i in 1..=steps {
        if is_cancelled() {
            return Err("动作已取消".to_string());
        }
        let u = i as f64 / steps as f64;
        let t = minimum_jerk(u);
        let mt = 1.0 - t;
        let x = (mt * mt * (plan.start_px as f64)
            + 2.0 * mt * t * plan.ctrl_px
            + t * t * (plan.end_px as f64))
        .round() as i32;
        let y = (mt * mt * (plan.start_py as f64)
            + 2.0 * mt * t * plan.ctrl_py
            + t * t * (plan.end_py as f64))
        .round() as i32;
        send_mouse_abs_pixel(x, y, 0, 0)?;

        let desired = Duration::from_millis((plan.duration_ms as f64 * u) as u64);
        let elapsed = started.elapsed();
        if desired > elapsed {
            thread::sleep(desired - elapsed);
        }
    }
    Ok(())
}

/// Convenience wrapper: plan + execute smooth mouse motion without a preview callback.
pub fn move_mouse_smooth<F>(
    monitor: &MonitorInfo,
    target_px: i32,
    target_py: i32,
    duration_override_ms: Option<u64>,
    is_cancelled: F,
) -> Result<CursorTrail, String>
where
    F: Fn() -> bool,
{
    let plan = plan_mouse_move(monitor, target_px, target_py, duration_override_ms);
    run_mouse_move_plan(&plan, is_cancelled)?;
    Ok(plan.trail)
}

/// Interruptible sleep used by lead-in visual cursor preview (Plan 2) so human takeover / Esc
/// aborts within ~16ms before the physical click ever lands.
pub fn sleep_interruptible<F>(ms: u64, is_cancelled: F) -> Result<(), String>
where
    F: Fn() -> bool,
{
    let target = Duration::from_millis(ms);
    let started = Instant::now();
    while started.elapsed() < target {
        if is_cancelled() {
            return Err("动作已取消".to_string());
        }
        let remain = target.saturating_sub(started.elapsed());
        thread::sleep(remain.min(Duration::from_millis(16)));
    }
    if is_cancelled() {
        return Err("动作已取消".to_string());
    }
    Ok(())
}

/// Sends relative mouse delta (`MOUSEEVENTF_MOVE` without `ABSOLUTE`), compatible with 3D locked-cursor games.
#[cfg(windows)]
pub fn move_mouse_relative(dx: i32, dy: i32) -> Result<(), String> {
    use std::mem::size_of;
    use windows::Win32::UI::Input::KeyboardAndMouse::{
        SendInput, INPUT, INPUT_0, INPUT_MOUSE, MOUSEEVENTF_MOVE, MOUSEINPUT,
    };

    let input = INPUT {
        r#type: INPUT_MOUSE,
        Anonymous: INPUT_0 {
            mi: MOUSEINPUT {
                dx,
                dy,
                mouseData: 0,
                dwFlags: MOUSEEVENTF_MOVE,
                time: 0,
                dwExtraInfo: AI_INJECTED_EXTRA_INFO,
            },
        },
    };
    unsafe {
        if SendInput(&[input], size_of::<INPUT>() as i32) == 0 {
            return Err("相对鼠标位移注入失败".to_string());
        }
    }
    Ok(())
}

#[cfg(not(windows))]
pub fn move_mouse_relative(_dx: i32, _dy: i32) -> Result<(), String> {
    Ok(())
}

#[cfg(windows)]
pub fn click_mouse<F>(
    button: &str,
    clicks: u32,
    expected_pos: Option<(i32, i32)>,
    is_cancelled: F,
) -> Result<(), String>
where
    F: Fn() -> bool,
{
    use std::mem::size_of;
    use windows::Win32::UI::Input::KeyboardAndMouse::{
        SendInput, INPUT, INPUT_0, INPUT_MOUSE, MOUSEEVENTF_LEFTDOWN, MOUSEEVENTF_LEFTUP,
        MOUSEEVENTF_MIDDLEDOWN, MOUSEEVENTF_MIDDLEUP, MOUSEEVENTF_RIGHTDOWN, MOUSEEVENTF_RIGHTUP,
        MOUSEINPUT,
    };

    let (down_flag, up_flag) = match button.to_ascii_lowercase().as_str() {
        "right" => (MOUSEEVENTF_RIGHTDOWN, MOUSEEVENTF_RIGHTUP),
        "middle" => (MOUSEEVENTF_MIDDLEDOWN, MOUSEEVENTF_MIDDLEUP),
        _ => (MOUSEEVENTF_LEFTDOWN, MOUSEEVENTF_LEFTUP),
    };

    let count = clicks.clamp(1, 3);
    for idx in 0..count {
        if is_cancelled() {
            return Err("动作已取消".to_string());
        }
        // P1-09B: verify cursor position right before EVERY MouseDown (catches small human drift during multi-clicks)
        if let Some((px, py)) = expected_pos {
            let (now_x, now_y) = get_cursor_pos();
            if (now_x - px).abs() + (now_y - py).abs() > 24 {
                return Err("动作已取消（点击前检测到光标位置偏移）".to_string());
            }
        }
        let down = INPUT {
            r#type: INPUT_MOUSE,
            Anonymous: INPUT_0 {
                mi: MOUSEINPUT {
                    dwFlags: down_flag,
                    dwExtraInfo: AI_INJECTED_EXTRA_INFO,
                    ..Default::default()
                },
            },
        };
        let up = INPUT {
            r#type: INPUT_MOUSE,
            Anonymous: INPUT_0 {
                mi: MOUSEINPUT {
                    dwFlags: up_flag,
                    dwExtraInfo: AI_INJECTED_EXTRA_INFO,
                    ..Default::default()
                },
            },
        };
        unsafe {
            if SendInput(&[down], size_of::<INPUT>() as i32) == 0 {
                return Err("鼠标按下注入失败".to_string());
            }
            // Once MouseDown succeeded, ALWAYS pair it with MouseUp even if cancelled during press
            thread::sleep(Duration::from_millis(24));
            if SendInput(&[up], size_of::<INPUT>() as i32) == 0 {
                return Err("鼠标抬起注入失败".to_string());
            }
        }
        if idx + 1 < count {
            sleep_interruptible(65, &is_cancelled)?;
        }
    }
    Ok(())
}

#[cfg(not(windows))]
pub fn click_mouse<F>(
    _button: &str,
    _clicks: u32,
    _expected_pos: Option<(i32, i32)>,
    is_cancelled: F,
) -> Result<(), String>
where
    F: Fn() -> bool,
{
    if is_cancelled() {
        return Err("动作已取消".to_string());
    }
    Ok(())
}

/// Smoothly drags from `(from_px, from_py)` to `(to_px, to_py)` using multi-step interpolation.
/// Invokes `before_mouse_down` AFTER reaching `(from_px, from_py)` and BEFORE sending `LEFTDOWN`
/// so any privacy/UIPI window appearing during origin approach aborts with zero mouse press (P0-C).
/// Always releases left mouse button even if cancelled mid-drag so mouse state never gets stuck.
#[cfg(windows)]
pub fn drag_mouse_smooth<F, G>(
    monitor: &MonitorInfo,
    from_px: i32,
    from_py: i32,
    to_px: i32,
    to_py: i32,
    is_cancelled: F,
    before_mouse_down: G,
) -> Result<CursorTrail, String>
where
    F: Fn() -> bool,
    G: Fn() -> Result<(), String>,
{
    use std::mem::size_of;
    use windows::Win32::UI::Input::KeyboardAndMouse::{
        SendInput, INPUT, INPUT_0, INPUT_MOUSE, MOUSEEVENTF_LEFTDOWN, MOUSEEVENTF_LEFTUP,
        MOUSEINPUT,
    };

    // 1. Move smoothly to drag origin
    move_mouse_smooth(monitor, from_px, from_py, Some(130), &is_cancelled)?;
    if is_cancelled() {
        return Err("动作已取消".to_string());
    }
    // P0-C: Re-verify target windows right before MouseDown (after 130ms move to origin)
    before_mouse_down()?;
    // P0-01: Re-check cancellation AFTER safety callback right before MouseDown injection!
    if is_cancelled() {
        return Err("动作已取消".to_string());
    }

    // 2. Press left button
    let down = INPUT {
        r#type: INPUT_MOUSE,
        Anonymous: INPUT_0 {
            mi: MOUSEINPUT {
                dwFlags: MOUSEEVENTF_LEFTDOWN,
                dwExtraInfo: AI_INJECTED_EXTRA_INFO,
                ..Default::default()
            },
        },
    };
    let up = INPUT {
        r#type: INPUT_MOUSE,
        Anonymous: INPUT_0 {
            mi: MOUSEINPUT {
                dwFlags: MOUSEEVENTF_LEFTUP,
                dwExtraInfo: AI_INJECTED_EXTRA_INFO,
                ..Default::default()
            },
        },
    };
    unsafe {
        if SendInput(&[down], size_of::<INPUT>() as i32) == 0 {
            return Err("拖拽按下注入失败".to_string());
        }
    }
    thread::sleep(Duration::from_millis(35));

    // 3. Interpolate smoothly to destination while holding left button
    let dx = (to_px - from_px) as f64;
    let dy = (to_py - from_py) as f64;
    let dist = (dx * dx + dy * dy).sqrt();
    let duration_ms = (dist / 1.8).clamp(180.0, 480.0) as u64;
    let steps = ((duration_ms / 12).clamp(12, 40)) as usize;
    let started = Instant::now();

    let mut cancelled = false;
    let mut move_err: Option<String> = None;
    for i in 1..=steps {
        if is_cancelled() {
            cancelled = true;
            break;
        }
        let u = i as f64 / steps as f64;
        let t = minimum_jerk(u);
        let x = (from_px as f64 + dx * t).round() as i32;
        let y = (from_py as f64 + dy * t).round() as i32;
        if let Err(e) = send_mouse_abs_pixel(x, y, 0, 0) {
            move_err = Some(e);
            break;
        }
        let desired = Duration::from_millis((duration_ms as f64 * u) as u64);
        let elapsed = started.elapsed();
        if desired > elapsed {
            thread::sleep(desired - elapsed);
        }
    }

    // 4. Always release left button
    thread::sleep(Duration::from_millis(25));
    unsafe {
        let _ = SendInput(&[up], size_of::<INPUT>() as i32);
    }

    if let Some(e) = move_err {
        return Err(e);
    }
    if cancelled {
        return Err("动作已取消".to_string());
    }

    Ok(CursorTrail {
        id: TRAIL_ID_SEQ.fetch_add(1, Ordering::Relaxed),
        from_x: (from_px - monitor.x) as f64,
        from_y: (from_py - monitor.y) as f64,
        ctrl_x: ((from_px + to_px) as f64 * 0.5) - (monitor.x as f64),
        ctrl_y: ((from_py + to_py) as f64 * 0.5) - (monitor.y as f64),
        to_x: (to_px - monitor.x) as f64,
        to_y: (to_py - monitor.y) as f64,
        duration_ms,
    })
}

#[cfg(not(windows))]
pub fn drag_mouse_smooth<F, G>(
    monitor: &MonitorInfo,
    from_px: i32,
    from_py: i32,
    to_px: i32,
    to_py: i32,
    _is_cancelled: F,
    before_mouse_down: G,
) -> Result<CursorTrail, String>
where
    F: Fn() -> bool,
    G: Fn() -> Result<(), String>,
{
    before_mouse_down()?;
    Ok(CursorTrail {
        id: TRAIL_ID_SEQ.fetch_add(1, Ordering::Relaxed),
        from_x: (from_px - monitor.x) as f64,
        from_y: (from_py - monitor.y) as f64,
        ctrl_x: ((from_px + to_px) as f64 * 0.5) - (monitor.x as f64),
        ctrl_y: ((from_py + to_py) as f64 * 0.5) - (monitor.y as f64),
        to_x: (to_px - monitor.x) as f64,
        to_y: (to_py - monitor.y) as f64,
        duration_ms: 200,
    })
}

#[cfg(windows)]
pub fn scroll_mouse(delta_x: i32, delta_y: i32) -> Result<(), String> {
    use std::mem::size_of;
    use windows::Win32::UI::Input::KeyboardAndMouse::{
        SendInput, INPUT, INPUT_0, INPUT_MOUSE, MOUSEEVENTF_HWHEEL, MOUSEEVENTF_WHEEL, MOUSEINPUT,
    };

    let mut events = Vec::new();
    if delta_y != 0 {
        events.push(INPUT {
            r#type: INPUT_MOUSE,
            Anonymous: INPUT_0 {
                mi: MOUSEINPUT {
                    mouseData: delta_y as u32,
                    dwFlags: MOUSEEVENTF_WHEEL,
                    dwExtraInfo: AI_INJECTED_EXTRA_INFO,
                    ..Default::default()
                },
            },
        });
    }
    if delta_x != 0 {
        events.push(INPUT {
            r#type: INPUT_MOUSE,
            Anonymous: INPUT_0 {
                mi: MOUSEINPUT {
                    mouseData: delta_x as u32,
                    dwFlags: MOUSEEVENTF_HWHEEL,
                    dwExtraInfo: AI_INJECTED_EXTRA_INFO,
                    ..Default::default()
                },
            },
        });
    }
    if !events.is_empty() {
        unsafe {
            if SendInput(&events, size_of::<INPUT>() as i32) == 0 {
                return Err("滚轮注入失败".to_string());
            }
        }
    }
    Ok(())
}

#[cfg(not(windows))]
pub fn scroll_mouse(_delta_x: i32, _delta_y: i32) -> Result<(), String> {
    Ok(())
}

#[cfg(windows)]
fn is_extended_vk(vk: u16) -> bool {
    matches!(
        vk,
        0x21..=0x28 // PageUp, PageDown, End, Home, Left, Up, Right, Down
        | 0x2D      // Insert
        | 0x2E      // Delete
        | 0x5B      // LWin
        | 0x5C      // RWin
        | 0x5D      // Apps
        | 0xA3      // RControl
        | 0xA5      // RMenu
    )
}

#[cfg(windows)]
fn send_vk_scancode(vk: u16, key_up: bool) -> Result<(), String> {
    use std::mem::size_of;
    use windows::Win32::UI::Input::KeyboardAndMouse::{
        MapVirtualKeyW, SendInput, INPUT, INPUT_0, INPUT_KEYBOARD, KEYBDINPUT,
        KEYEVENTF_EXTENDEDKEY, KEYEVENTF_KEYUP, KEYEVENTF_SCANCODE, MAPVK_VK_TO_VSC, VIRTUAL_KEY,
    };

    unsafe {
        let scan = MapVirtualKeyW(vk as u32, MAPVK_VK_TO_VSC) as u16;
        let mut flags = if scan != 0 {
            KEYEVENTF_SCANCODE
        } else {
            Default::default()
        };
        if is_extended_vk(vk) {
            flags |= KEYEVENTF_EXTENDEDKEY;
        }
        if key_up {
            flags |= KEYEVENTF_KEYUP;
        }
        let input = INPUT {
            r#type: INPUT_KEYBOARD,
            Anonymous: INPUT_0 {
                ki: KEYBDINPUT {
                    wVk: if scan != 0 { VIRTUAL_KEY(0) } else { VIRTUAL_KEY(vk) },
                    wScan: scan,
                    dwFlags: flags,
                    time: 0,
                    dwExtraInfo: AI_INJECTED_EXTRA_INFO,
                },
            },
        };
        if SendInput(&[input], size_of::<INPUT>() as i32) == 0 {
            return Err(format!("键盘事件注入失败 (vk=0x{vk:02X})"));
        }
    }
    Ok(())
}

pub fn parse_key_name(name: &str) -> Option<u16> {
    let k = name.trim().to_ascii_lowercase();
    let vk = match k.as_str() {
        "ctrl" | "control" | "lctrl" => 0x11,
        "rctrl" => 0xA3,
        "alt" | "menu" | "lalt" => 0x12,
        "ralt" => 0xA5,
        "shift" | "lshift" => 0x10,
        "rshift" => 0xA1,
        "win" | "meta" | "super" | "lwin" => 0x5B,
        "rwin" => 0x5C,
        "enter" | "return" => 0x0D,
        "esc" | "escape" => 0x1B,
        "tab" => 0x09,
        "space" => 0x20,
        "backspace" | "back" | "bs" => 0x08,
        "delete" | "del" => 0x2E,
        "insert" | "ins" => 0x2D,
        "home" => 0x24,
        "end" => 0x23,
        "pageup" | "pgup" => 0x21,
        "pagedown" | "pgdn" => 0x22,
        "left" | "arrowleft" => 0x25,
        "up" | "arrowup" => 0x26,
        "right" | "arrowright" => 0x27,
        "down" | "arrowdown" => 0x28,
        "f1" => 0x70,
        "f2" => 0x71,
        "f3" => 0x72,
        "f4" => 0x73,
        "f5" => 0x74,
        "f6" => 0x75,
        "f7" => 0x76,
        "f8" => 0x77,
        "f9" => 0x78,
        "f10" => 0x79,
        "f11" => 0x7A,
        "f12" => 0x7B,
        _ if k.len() == 1 => {
            let b = k.as_bytes()[0];
            if b.is_ascii_alphanumeric() {
                b.to_ascii_uppercase() as u16
            } else {
                return None;
            }
        }
        _ => return None,
    };
    Some(vk)
}

/// Presses a single key or chord (e.g. `["Ctrl", "C"]` or `["W"]` with `hold_ms`).
/// Tracks all held keys so `release_all_held_keys()` prevents stuck keys on emergency stop.
#[cfg(windows)]
pub fn press_keys<F>(keys: &[String], hold_ms: Option<u64>, is_cancelled: F) -> Result<(), String>
where
    F: Fn() -> bool,
{
    let mut vks = Vec::with_capacity(keys.len());
    for k in keys {
        let vk = parse_key_name(k).ok_or_else(|| format!("不支持的按键名: {k}"))?;
        vks.push(vk);
    }
    if vks.is_empty() {
        return Ok(());
    }

    // P1-09C: release all already-pressed keys on any mid-chord SendInput error or cancellation
    for &vk in &vks {
        if is_cancelled() {
            release_all_held_keys();
            return Err("动作已取消".to_string());
        }
        if let Err(e) = send_vk_scancode(vk, false) {
            release_all_held_keys();
            return Err(e);
        }
        if let Ok(mut guard) = held_keys().lock() {
            if !guard.contains(&vk) {
                guard.push(vk);
            }
        }
        thread::sleep(Duration::from_millis(12));
    }

    let hold = hold_ms.unwrap_or(28).min(5_000);
    let started = Instant::now();
    while started.elapsed() < Duration::from_millis(hold) {
        if is_cancelled() {
            release_all_held_keys();
            return Err("动作已取消".to_string());
        }
        thread::sleep(Duration::from_millis(12));
    }

    for &vk in vks.iter().rev() {
        let _ = send_vk_scancode(vk, true);
        if let Ok(mut guard) = held_keys().lock() {
            guard.retain(|&x| x != vk);
        }
        thread::sleep(Duration::from_millis(10));
    }
    Ok(())
}

#[cfg(not(windows))]
pub fn press_keys<F>(_keys: &[String], _hold_ms: Option<u64>, _is_cancelled: F) -> Result<(), String>
where
    F: Fn() -> bool,
{
    Ok(())
}

/// Immediately releases all AI-held keys plus common modifier keys to prevent stuck keys on emergency stop.
#[cfg(windows)]
pub fn release_all_held_keys() {
    let mut to_release = Vec::new();
    if let Ok(mut guard) = held_keys().lock() {
        to_release.append(&mut *guard);
    }
    // Always ensure standard modifiers are not left down by interrupted chords.
    for &mod_vk in &[0x11u16, 0x12, 0x10, 0x5B, 0xA3, 0xA5] {
        if !to_release.contains(&mod_vk) {
            to_release.push(mod_vk);
        }
    }
    for vk in to_release.into_iter().rev() {
        let _ = send_vk_scancode(vk, true);
    }
}

#[cfg(not(windows))]
pub fn release_all_held_keys() {}

/// Types Unicode text safely: short single-line text uses `KEYEVENTF_UNICODE`,
/// while long or multi-line text backs up the user clipboard, pastes via `Ctrl+V`,
/// and restores the original clipboard after a short delay.
#[cfg(windows)]
pub fn type_text<F>(text: &str, submit: bool, is_cancelled: F) -> Result<(), String>
where
    F: Fn() -> bool,
{
    if text.chars().count() <= 32 && !text.contains('\n') && !text.contains('\r') {
        send_unicode_string(text, &is_cancelled)?;
    } else {
        paste_text_preserving_clipboard(text, &is_cancelled)?;
    }
    if submit && !is_cancelled() {
        press_keys(&["Enter".to_string()], Some(20), is_cancelled)?;
    }
    Ok(())
}

#[cfg(not(windows))]
pub fn type_text<F>(_text: &str, _submit: bool, _is_cancelled: F) -> Result<(), String>
where
    F: Fn() -> bool,
{
    Ok(())
}

#[cfg(windows)]
fn send_unicode_string<F>(text: &str, is_cancelled: &F) -> Result<(), String>
where
    F: Fn() -> bool,
{
    use std::mem::size_of;
    use windows::Win32::UI::Input::KeyboardAndMouse::{
        SendInput, INPUT, INPUT_0, INPUT_KEYBOARD, KEYBDINPUT, KEYEVENTF_KEYUP, KEYEVENTF_UNICODE,
        VIRTUAL_KEY,
    };

    for code_unit in text.encode_utf16() {
        if is_cancelled() {
            return Err("动作已取消".to_string());
        }
        let pair = [
            INPUT {
                r#type: INPUT_KEYBOARD,
                Anonymous: INPUT_0 {
                    ki: KEYBDINPUT {
                        wVk: VIRTUAL_KEY(0),
                        wScan: code_unit,
                        dwFlags: KEYEVENTF_UNICODE,
                        time: 0,
                        dwExtraInfo: AI_INJECTED_EXTRA_INFO,
                    },
                },
            },
            INPUT {
                r#type: INPUT_KEYBOARD,
                Anonymous: INPUT_0 {
                    ki: KEYBDINPUT {
                        wVk: VIRTUAL_KEY(0),
                        wScan: code_unit,
                        dwFlags: KEYEVENTF_UNICODE | KEYEVENTF_KEYUP,
                        time: 0,
                        dwExtraInfo: AI_INJECTED_EXTRA_INFO,
                    },
                },
            },
        ];
        unsafe {
            if SendInput(&pair, size_of::<INPUT>() as i32) == 0 {
                return Err("Unicode 文本输入被拦截".to_string());
            }
        }
        thread::sleep(Duration::from_millis(6));
    }
    Ok(())
}

#[cfg(windows)]
fn read_clipboard_utf16() -> Option<Vec<u16>> {
    use windows::Win32::Foundation::{HGLOBAL, HWND};
    use windows::Win32::System::DataExchange::{CloseClipboard, GetClipboardData, OpenClipboard};
    use windows::Win32::System::Memory::{GlobalLock, GlobalUnlock};

    const CF_UNICODETEXT: u32 = 13;
    unsafe {
        if OpenClipboard(HWND::default()).is_err() {
            return None;
        }
        let result = (|| {
            let handle = GetClipboardData(CF_UNICODETEXT).ok()?;
            let hglobal = HGLOBAL(handle.0);
            let ptr = GlobalLock(hglobal) as *const u16;
            if ptr.is_null() {
                return None;
            }
            let mut len = 0usize;
            while *ptr.add(len) != 0 {
                len += 1;
            }
            let data = std::slice::from_raw_parts(ptr, len + 1).to_vec();
            let _ = GlobalUnlock(hglobal);
            Some(data)
        })();
        let _ = CloseClipboard();
        result
    }
}

#[cfg(windows)]
fn write_clipboard_utf16(utf16_nul: &[u16]) -> Result<(), String> {
    use windows::Win32::Foundation::{HANDLE, HWND};
    use windows::Win32::System::DataExchange::{
        CloseClipboard, EmptyClipboard, OpenClipboard, SetClipboardData,
    };
    use windows::Win32::System::Memory::{GlobalAlloc, GlobalLock, GlobalUnlock, GMEM_MOVEABLE};

    const CF_UNICODETEXT: u32 = 13;
    unsafe {
        OpenClipboard(HWND::default()).map_err(|e| format!("打开剪贴板失败: {e}"))?;
        let res = (|| -> Result<(), String> {
            EmptyClipboard().map_err(|e| format!("清空剪贴板失败: {e}"))?;
            let byte_len = utf16_nul.len() * 2;
            let hmem = GlobalAlloc(GMEM_MOVEABLE, byte_len)
                .map_err(|e| format!("分配剪贴板内存失败: {e}"))?;
            let ptr = GlobalLock(hmem) as *mut u16;
            if ptr.is_null() {
                return Err("锁定剪贴板内存失败".to_string());
            }
            std::ptr::copy_nonoverlapping(utf16_nul.as_ptr(), ptr, utf16_nul.len());
            let _ = GlobalUnlock(hmem);
            SetClipboardData(CF_UNICODETEXT, HANDLE(hmem.0))
                .map_err(|e| format!("写入剪贴板失败: {e}"))?;
            Ok(())
        })();
        let _ = CloseClipboard();
        res
    }
}

#[cfg(windows)]
fn paste_text_preserving_clipboard<F>(text: &str, is_cancelled: &F) -> Result<(), String>
where
    F: Fn() -> bool,
{
    let previous = read_clipboard_utf16();
    let payload: Vec<u16> = text.encode_utf16().chain(Some(0)).collect();
    write_clipboard_utf16(&payload)?;
    let paste_res = press_keys(&["Ctrl".to_string(), "V".to_string()], Some(24), is_cancelled);
    thread::sleep(Duration::from_millis(120));
    if let Some(prev) = previous {
        let _ = write_clipboard_utf16(&prev);
    }
    paste_res
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normalized_coordinate_mapping_respects_monitor_offset() {
        let m = MonitorInfo {
            index: 1,
            name: "DISPLAY2".to_string(),
            is_primary: false,
            x: -1920,
            y: 0,
            width: 1920,
            height: 1080,
        };
        assert_eq!(normalized_to_physical(&m, 0.0, 0.0), (-1920, 0));
        assert_eq!(normalized_to_physical(&m, 1000.0, 1000.0), (-1, 1079));
        assert_eq!(normalized_to_physical(&m, 500.0, 500.0), (-960, 540));
    }

    #[test]
    fn interruptible_sleep_aborts_immediately_when_cancelled() {
        let start = std::time::Instant::now();
        let err = sleep_interruptible(500, || true).unwrap_err();
        assert_eq!(err, "动作已取消");
        assert!(start.elapsed().as_millis() < 50);

        // Normal sleep respects requested duration
        let start2 = std::time::Instant::now();
        sleep_interruptible(40, || false).unwrap();
        assert!(start2.elapsed().as_millis() >= 38);
    }

    #[test]
    fn click_mouse_aborts_immediately_before_mousedown_when_cancelled() {
        let err = click_mouse("left", 3, None, || true).unwrap_err();
        assert_eq!(err, "动作已取消");
    }

    #[test]
    fn drag_mouse_smooth_aborts_before_mousedown_on_privacy_recheck() {
        // P0-C: if target becomes a privacy window during approach to drag origin,
        // `before_mouse_down` MUST abort with the privacy error BEFORE sending LEFTDOWN.
        let m = crate::platform::capture::resolve_monitor("primary").unwrap_or(MonitorInfo {
            index: 0,
            name: "PRIMARY".to_string(),
            is_primary: true,
            x: 0,
            y: 0,
            width: 1920,
            height: 1080,
        });
        let (cx, cy) = get_cursor_pos();
        let err = drag_mouse_smooth(
            &m,
            cx,
            cy,
            cx + 40,
            cy + 40,
            || false,
            || Err("PRIVACY_HIT:1password".to_string()),
        )
        .unwrap_err();
        assert_eq!(err, "PRIVACY_HIT:1password");
    }

    #[test]
    fn drag_mouse_smooth_aborts_if_cancelled_during_safety_callback() {
        // P0-01: if emergency stop / takeover occurs while `before_mouse_down` is querying
        // windows and the callback returns `Ok(())`, drag MUST still abort before LEFTDOWN.
        use std::sync::atomic::{AtomicBool, Ordering};
        let m = crate::platform::capture::resolve_monitor("primary").unwrap_or(MonitorInfo {
            index: 0,
            name: "PRIMARY".to_string(),
            is_primary: true,
            x: 0,
            y: 0,
            width: 1920,
            height: 1080,
        });
        let (cx, cy) = get_cursor_pos();
        let cancelled = AtomicBool::new(false);
        let err = drag_mouse_smooth(
            &m,
            cx,
            cy,
            cx + 40,
            cy + 40,
            || cancelled.load(Ordering::Acquire),
            || {
                cancelled.store(true, Ordering::Release);
                Ok(())
            },
        )
        .unwrap_err();
        assert_eq!(err, "动作已取消");
    }

    #[test]
    fn parse_common_keys() {
        assert_eq!(parse_key_name("Ctrl"), Some(0x11));
        assert_eq!(parse_key_name("Esc"), Some(0x1B));
        assert_eq!(parse_key_name("w"), Some(b'W' as u16));
        assert_eq!(parse_key_name("F5"), Some(0x74));
    }
}
