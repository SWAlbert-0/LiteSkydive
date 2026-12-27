use crate::lifecycle::InputPermit;
use base64::Engine;
use image::{ImageFormat, RgbaImage};
use serde::Serialize;
use std::io::Cursor;
use std::sync::atomic::{AtomicBool, AtomicIsize, AtomicU64, Ordering};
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

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MonitorRect {
    pub x: i32,
    pub y: i32,
    pub width: u32,
    pub height: u32,
}

impl MonitorRect {
    pub fn primary_fallback(width: u32, height: u32) -> Self {
        Self {
            x: 0,
            y: 0,
            width: width.max(1),
            height: height.max(1),
        }
    }

    pub fn right(&self) -> i32 {
        self.x.saturating_add(self.width as i32)
    }

    pub fn bottom(&self) -> i32 {
        self.y.saturating_add(self.height as i32)
    }

    pub fn contains_point(&self, px: i32, py: i32) -> bool {
        px >= self.x && px < self.right() && py >= self.y && py < self.bottom()
    }

    /// Maps 0..1000 monitor-normalized coordinates into physical virtual-desktop pixels.
    pub fn norm_to_physical(&self, nx: f64, ny: f64) -> (i32, i32) {
        let px = self.x + ((nx.clamp(0.0, 1000.0) / 1000.0) * (self.width as f64)).round() as i32;
        let py = self.y + ((ny.clamp(0.0, 1000.0) / 1000.0) * (self.height as f64)).round() as i32;
        (
            px.clamp(self.x, self.right().saturating_sub(1)),
            py.clamp(self.y, self.bottom().saturating_sub(1)),
        )
    }

    /// Maps physical virtual-desktop pixels into 0..1000 monitor-normalized coordinates.
    #[allow(dead_code)]
    pub fn physical_to_norm(&self, px: i32, py: i32) -> (i32, i32) {
        let rx = (px - self.x).clamp(0, self.width as i32);
        let ry = (py - self.y).clamp(0, self.height as i32);
        (
            ((rx as i64 * 1000) / (self.width.max(1) as i64)).clamp(0, 1000) as i32,
            ((ry as i64 * 1000) / (self.height.max(1) as i64)).clamp(0, 1000) as i32,
        )
    }

    /// Clips a virtual-desktop window rect into monitor-local [0..width, 0..height] bounds.
    pub fn clip_window_local(&self, rect: (i32, i32, i32, i32)) -> Option<(u32, u32, u32, u32)> {
        let l = (rect.0 - self.x).max(0);
        let t = (rect.1 - self.y).max(0);
        let r = (rect.2 - self.x).min(self.width as i32);
        let b = (rect.3 - self.y).min(self.height as i32);
        if r <= l || b <= t {
            return None;
        }
        Some((l as u32, t as u32, r as u32, b as u32))
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MonitorInfo {
    pub index: usize,
    pub name: String,
    pub is_primary: bool,
    pub x: i32,
    pub y: i32,
    pub width: u32,
    pub height: u32,
}

impl MonitorInfo {
    pub fn rect(&self) -> MonitorRect {
        MonitorRect {
            x: self.x,
            y: self.y,
            width: self.width.max(1),
            height: self.height.max(1),
        }
    }
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct CaptureResult {
    #[serde(default)]
    pub screen_x: i32,
    #[serde(default)]
    pub screen_y: i32,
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

impl CaptureResult {
    pub fn monitor_rect(&self) -> MonitorRect {
        MonitorRect {
            x: self.screen_x,
            y: self.screen_y,
            width: self.screen_width.max(1),
            height: self.screen_height.max(1),
        }
    }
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
    #[serde(skip)]
    pub job_id: u64,
}

const STOP_BIT: u64 = 1 << 63;
static KEYBOARD_READY: AtomicBool = AtomicBool::new(false);
static MOUSE_READY: AtomicBool = AtomicBool::new(false);
static ESC_PRESSES: AtomicU64 = AtomicU64::new(0);
static ESC_PAIRS: AtomicU64 = AtomicU64::new(0);
static ESC_HANDLED: AtomicU64 = AtomicU64::new(0);
static ESC_WATCH: AtomicU64 = AtomicU64::new(0);
static ESC_WATCH_THREAD: std::sync::OnceLock<std::thread::Thread> = std::sync::OnceLock::new();
static ESC_POLLED: AtomicU64 = AtomicU64::new(0);
static MOVE_RECEIPTS: AtomicU64 = AtomicU64::new(0);
static CLICK_RECEIPTS: AtomicU64 = AtomicU64::new(0);
static INPUT_SEQUENCE: AtomicU64 = AtomicU64::new(1);

// The native input lane is serial. A marker only acknowledges our own event
// reaching the hook, never that the foreground application accepted an action.
struct PointerReceipt {
    expected: std::sync::atomic::AtomicUsize,
    observed: std::sync::atomic::AtomicUsize,
}

impl PointerReceipt {
    fn begin(&self) -> usize {
        let id = INPUT_SEQUENCE.fetch_add(1, Ordering::Relaxed) as usize;
        let tag = (id << 16) | 0x4c53;
        self.expected.store(tag, Ordering::Release);
        tag
    }

    fn observe(&self, tag: usize) {
        if tag != 0 && self.expected.load(Ordering::Acquire) == tag {
            self.observed.store(tag, Ordering::Release);
        }
    }

    fn seen(&self, tag: usize) -> bool {
        self.observed.load(Ordering::Acquire) == tag && self.expected.load(Ordering::Acquire) == tag
    }
}

static MOVED: PointerReceipt = PointerReceipt::new();
static PRESSED: PointerReceipt = PointerReceipt::new();

impl PointerReceipt {
    const fn new() -> Self {
        Self {
            expected: std::sync::atomic::AtomicUsize::new(0),
            observed: std::sync::atomic::AtomicUsize::new(0),
        }
    }
}

#[derive(Default)]
struct EscapePair {
    first: Option<u32>,
    down: bool,
}

impl EscapePair {
    // Use the event's monotonic Windows tick. Holding a key generates repeated
    // key-down messages, never an additional press until a key-up arrives.
    fn event(&mut self, time: u32, down: bool, enabled: bool) -> bool {
        if !enabled {
            *self = Self::default();
            return false;
        }
        if !down || self.down {
            self.down = down;
            return false;
        }
        self.down = true;
        if self.first.is_some_and(|t| time.wrapping_sub(t) <= 420) {
            self.first = None;
            true
        } else {
            self.first = Some(time);
            false
        }
    }
}

#[derive(Default)]
struct EscapeWatch {
    generation: u64,
    pair: EscapePair,
}

impl EscapeWatch {
    fn sample(&mut self, generation: u64, down: bool, now: u32) -> bool {
        if generation != self.generation {
            self.generation = generation;
            self.pair = EscapePair::default();
        }
        self.pair.event(now, down, generation != 0)
    }
}

// Called from the hook and the Escape-only fallback. A delayed observation from
// an earlier task must not stop its successor or produce a second stop event.
fn request_escape_stop(generation: u64, polled: bool) {
    if generation == 0
        || generation & STOP_BIT != 0
        || ESC_WATCH
            .compare_exchange(generation, generation | STOP_BIT, Ordering::SeqCst, Ordering::SeqCst)
            .is_err()
    {
        return;
    }
    if polled {
        ESC_POLLED.fetch_add(1, Ordering::Relaxed);
    } else {
        ESC_PAIRS.fetch_add(1, Ordering::Relaxed);
    }
    let signal = HookSignal {
        job_id: generation,
        kind: "double_esc".into(),
        detail: if polled { "检测到双击 Esc（按键状态）" } else { "检测到双击 Esc（全局钩子）" }.into(),
    };
    if !HOOK_SENDER.get().is_some_and(|tx| tx.send(signal).is_ok()) {
        KEYBOARD_READY.store(false, Ordering::Release);
        // Keep the barrier until an explicit stop clears it.
    }
}

pub(crate) fn stop_pending() -> bool {
    ESC_WATCH.load(Ordering::SeqCst) & STOP_BIT != 0
}

pub(crate) fn stop_pending_for(generation: u64) -> bool {
    ESC_WATCH.load(Ordering::SeqCst) == (generation | STOP_BIT)
}

pub(crate) fn consume_stop() {
    ESC_WATCH.store(0, Ordering::SeqCst);
}

// Only registration state and aggregate event counts. Never retain key contents.
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct HookStatus {
    keyboard_registered: bool,
    mouse_registered: bool,
    esc_presses: u64,
    esc_pairs: u64,
    esc_polled: u64,
    esc_handled: u64,
    move_receipts: u64,
    click_receipts: u64,
}

pub(crate) fn hook_status() -> HookStatus {
    HookStatus {
        keyboard_registered: KEYBOARD_READY.load(Ordering::Acquire),
        mouse_registered: MOUSE_READY.load(Ordering::Acquire),
        esc_presses: ESC_PRESSES.load(Ordering::Relaxed),
        esc_pairs: ESC_PAIRS.load(Ordering::Relaxed),
        esc_polled: ESC_POLLED.load(Ordering::Relaxed),
        esc_handled: ESC_HANDLED.load(Ordering::Relaxed),
        move_receipts: MOVE_RECEIPTS.load(Ordering::Relaxed),
        click_receipts: CLICK_RECEIPTS.load(Ordering::Relaxed),
    }
}
static LAST_WAKE_MS: AtomicU64 = AtomicU64::new(0);
static HOOK_SENDER: std::sync::OnceLock<std::sync::mpsc::Sender<HookSignal>> =
    std::sync::OnceLock::new();
static PILL_HWND: AtomicIsize = AtomicIsize::new(0);
static MOUSE_JOB: AtomicU64 = AtomicU64::new(0);
static MOUSE_PENDING: AtomicU64 = AtomicU64::new(0);
static PILL_REACHED: AtomicU64 = AtomicU64::new(0);

pub fn update_hook_flags(mouse_job: Option<u64>, double_esc: bool, generation: u64) {
    let watch = if double_esc { generation } else { 0 };
    // Runtime updates hold the same mutex. Only a concurrent Esc can win
    // this comparison, and its pending stop must survive the refresh.
    let current = ESC_WATCH.load(Ordering::SeqCst);
    if current != watch && current & STOP_BIT == 0
        && ESC_WATCH.compare_exchange(current, watch, Ordering::SeqCst, Ordering::SeqCst).is_ok()
        && watch != 0
    {
        if let Some(thread) = ESC_WATCH_THREAD.get() {
            thread.unpark();
        }
    }
    MOUSE_JOB.store(mouse_job.unwrap_or(0), Ordering::SeqCst);
}

pub(crate) fn mouse_pending(id: u64) -> bool {
    MOUSE_PENDING.load(Ordering::SeqCst) == id
}

pub(crate) fn reached_pill(id: u64) -> bool {
    PILL_REACHED.load(Ordering::SeqCst) == id
}

fn pill_distance((x, y): (i32, i32), (l, t, r, b): (i32, i32, i32, i32)) -> Option<u32> {
    if r <= l || b <= t { return None; }
    Some(x.abs_diff(x.clamp(l, r - 1)).saturating_add(y.abs_diff(y.clamp(t, b - 1))))
}

pub(crate) fn distance_to_pill() -> Option<u32> {
    let hwnd = PILL_HWND.load(Ordering::Relaxed);
    if hwnd == 0 || !unsafe { windows::Win32::UI::WindowsAndMessaging::IsWindowVisible(HWND(hwnd as *mut _)) }.as_bool() {
        return None;
    }
    pill_distance(get_cursor_pos(), get_window_rect(hwnd)?)
}

pub(crate) fn finish_mouse_gesture(id: u64) {
    let _ = MOUSE_PENDING.compare_exchange(id, 0, Ordering::SeqCst, Ordering::SeqCst);
}

#[derive(Default)]
struct MouseMotion {
    job: u64,
    last: (i32, i32),
    travel: (i32, i32),
    over_pill: bool,
    last_time: u32,
}

impl MouseMotion {
    fn moved(
        &mut self,
        job: u64,
        point: (i32, i32),
        injected: bool,
        dragging: bool,
        pill: Option<(i32, i32, i32, i32)>,
    ) -> bool {
        let previous = std::mem::replace(&mut self.last, point);
        if self.job != job {
            self.job = job;
            self.travel = (0, 0);
            self.over_pill = false;
            return false;
        }
        // An injected move shifts the reference position, never the human displacement.
        if injected {
            return false;
        }
        self.over_pill = (self.over_pill && dragging)
            || pill
                .is_some_and(|(l, t, r, b)| (l..r).contains(&point.0) && (t..b).contains(&point.1));
        if self.over_pill {
            self.travel = (0, 0);
            return false;
        }
        self.travel.0 += point.0 - previous.0;
        self.travel.1 += point.1 - previous.1;
        if self.travel.0.abs() + self.travel.1.abs() < 36 {
            return false;
        }
        self.travel = (0, 0);
        true
    }
}

thread_local! {
    static MOTION: std::cell::RefCell<MouseMotion> = Default::default();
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
pub fn list_monitors() -> Vec<MonitorInfo> {
    use windows::Win32::Foundation::BOOL;
    use windows::Win32::Graphics::Gdi::{
        EnumDisplayMonitors, GetMonitorInfoW, HDC, HMONITOR, MONITORINFO, MONITORINFOEXW,
    };

    const MONITORINFOF_PRIMARY_FLAG: u32 = 1;

    unsafe extern "system" fn enum_proc(
        hmon: HMONITOR,
        _hdc: HDC,
        _rc: *mut RECT,
        data: LPARAM,
    ) -> BOOL {
        let out = &mut *(data.0 as *mut Vec<MonitorInfo>);
        let mut info = MONITORINFOEXW::default();
        info.monitorInfo.cbSize = std::mem::size_of::<MONITORINFOEXW>() as u32;
        if GetMonitorInfoW(hmon, &mut info.monitorInfo as *mut MONITORINFO).as_bool() {
            let r = info.monitorInfo.rcMonitor;
            let w = (r.right - r.left).max(1) as u32;
            let h = (r.bottom - r.top).max(1) as u32;
            let end = info
                .szDevice
                .iter()
                .position(|&c| c == 0)
                .unwrap_or(info.szDevice.len());
            let dev = String::from_utf16_lossy(&info.szDevice[..end]);
            let is_primary = (info.monitorInfo.dwFlags & MONITORINFOF_PRIMARY_FLAG) != 0;
            out.push(MonitorInfo {
                index: out.len(),
                name: if dev.is_empty() {
                    format!("Display {}", out.len() + 1)
                } else {
                    dev
                },
                is_primary,
                x: r.left,
                y: r.top,
                width: w,
                height: h,
            });
        }
        BOOL(1)
    }

    let mut monitors: Vec<MonitorInfo> = Vec::new();
    unsafe {
        let _ = EnumDisplayMonitors(
            HDC::default(),
            None,
            Some(enum_proc),
            LPARAM(&mut monitors as *mut Vec<MonitorInfo> as isize),
        );
    }
    if monitors.is_empty() {
        let (sw, sh) = get_primary_screen_size();
        monitors.push(MonitorInfo {
            index: 0,
            name: "Primary".to_string(),
            is_primary: true,
            x: 0,
            y: 0,
            width: sw.max(1) as u32,
            height: sh.max(1) as u32,
        });
    } else {
        // Stable deterministic ordering: primary first, then left-to-right, top-to-bottom.
        monitors.sort_by_key(|m| (!m.is_primary, m.x, m.y));
        for (i, m) in monitors.iter_mut().enumerate() {
            m.index = i;
        }
    }
    monitors
}

#[cfg(not(windows))]
pub fn list_monitors() -> Vec<MonitorInfo> {
    vec![MonitorInfo {
        index: 0,
        name: "Primary".to_string(),
        is_primary: true,
        x: 0,
        y: 0,
        width: 1920,
        height: 1080,
    }]
}

pub(crate) fn resolve_target_monitor_from(
    monitors: &[MonitorInfo],
    mode: &str,
    focus_rect: Option<(i32, i32, i32, i32)>,
    cursor_pos: (i32, i32),
) -> MonitorRect {
    let primary = monitors
        .iter()
        .find(|m| m.is_primary)
        .or_else(|| monitors.first())
        .map(MonitorInfo::rect)
        .unwrap_or_else(|| {
            let (sw, sh) = get_primary_screen_size();
            MonitorRect::primary_fallback(sw.max(1) as u32, sh.max(1) as u32)
        });

    let trimmed = mode.trim();
    if let Some(idx_str) = trimmed.strip_prefix("monitor:") {
        if let Ok(idx) = idx_str.parse::<usize>() {
            if let Some(found) = monitors.iter().find(|m| m.index == idx).or_else(|| monitors.get(idx)) {
                return found.rect();
            }
        }
        return primary;
    }

    if trimmed == "active_window" {
        if let Some((l, t, r, b)) = focus_rect {
            if r > l && b > t {
                // Pick the monitor with the largest overlap area with the foreground window.
                let mut best: Option<(i64, MonitorRect)> = None;
                for m in monitors {
                    let rect = m.rect();
                    let ox = (r.min(rect.right()) - l.max(rect.x)).max(0) as i64;
                    let oy = (b.min(rect.bottom()) - t.max(rect.y)).max(0) as i64;
                    let area = ox * oy;
                    if area > 0 && best.is_none_or(|(best_area, _)| area > best_area) {
                        best = Some((area, rect));
                    }
                }
                if let Some((_, rect)) = best {
                    return rect;
                }
            }
        }
        if let Some(m) = monitors.iter().find(|m| m.rect().contains_point(cursor_pos.0, cursor_pos.1)) {
            return m.rect();
        }
    }

    primary
}

pub fn resolve_target_monitor(mode: &str, foreground_hwnd: Option<isize>) -> MonitorRect {
    let monitors = list_monitors();
    let focus_rect = foreground_hwnd.and_then(get_window_rect);
    resolve_target_monitor_from(&monitors, mode, focus_rect, get_cursor_pos())
}

pub fn resolve_window_monitor(hwnd: isize) -> MonitorRect {
    let monitors = list_monitors();
    resolve_target_monitor_from(&monitors, "active_window", get_window_rect(hwnd), get_cursor_pos())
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
    PILL_HWND.store(hwnd_raw, Ordering::Relaxed);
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
    let (sw, sh) = get_primary_screen_size();
    if sw <= 0 || sh <= 0 {
        return Err("无法获取主显示器分辨率".to_string());
    }
    capture_monitor_pixels(MonitorRect::primary_fallback(sw as u32, sh as u32))
}

#[cfg(windows)]
pub(crate) fn capture_monitor_pixels(mon: MonitorRect) -> Result<(u32, u32, Vec<u8>), String> {
    let width = mon.width as i32;
    let height = mon.height as i32;
    if width <= 0 || height <= 0 {
        return Err("无法获取目标显示器分辨率".to_string());
    }

    let (w, h, rgba) = unsafe {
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
            mon.x,
            mon.y,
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
#[allow(dead_code)]
pub fn capture_primary_screen(max_width: u32) -> Result<CaptureResult, String> {
    let (sw, sh) = get_primary_screen_size();
    if sw <= 0 || sh <= 0 {
        return Err("无法获取主显示器分辨率".to_string());
    }
    capture_screen_for_monitor(MonitorRect::primary_fallback(sw as u32, sh as u32), max_width)
}

#[cfg(windows)]
pub fn capture_screen_for_monitor(
    mon: MonitorRect,
    max_width: u32,
) -> Result<CaptureResult, String> {
    let t0 = Instant::now();
    let (w, h, rgba) = capture_monitor_pixels(mon)?;
    let capture_ms = t0.elapsed().as_millis() as u64;
    let t1 = Instant::now();

    let img = RgbaImage::from_raw(w, h, rgba).ok_or("构建 RgbaImage 失败")?;
    let fingerprint = rgba_signature(&img, w, h);
    let (out_w, out_h) = if max_width > 0 && w > max_width {
        let target_h = ((h as f64) * (max_width as f64) / (w as f64)).round() as u32;
        (max_width, target_h.max(1))
    } else {
        (w, h)
    };
    let raw_rgba = img.into_raw();
    let rgb_raw = crate::video_stream::downsample_4ch_box_to_rgb(
        &raw_rgba,
        (w as usize) * 4,
        w,
        h,
        out_w,
        out_h,
        false,
    );
    let rgb = image::RgbImage::from_raw(out_w, out_h, rgb_raw).ok_or("构建 RgbImage 失败")?;
    let mut jpeg_bytes = Cursor::new(Vec::new());
    rgb.write_to(&mut jpeg_bytes, ImageFormat::Jpeg)
        .map_err(|e| format!("JPEG 编码失败: {e}"))?;
    let encode_ms = t1.elapsed().as_millis() as u64;

    let b64 = base64::engine::general_purpose::STANDARD.encode(jpeg_bytes.into_inner());
    Ok(CaptureResult {
        screen_x: mon.x,
        screen_y: mon.y,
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

#[cfg(windows)]
pub fn capture_signature_for_monitor(mon: MonitorRect) -> Result<(MonitorRect, Vec<u8>), String> {
    let (w, h, rgba) = capture_monitor_pixels(mon)?;
    let actual = MonitorRect {
        x: mon.x,
        y: mon.y,
        width: w,
        height: h,
    };
    Ok((actual, rgba_signature(&rgba, w, h)))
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

// TokenElevation alone cannot distinguish a restricted low-integrity process
// from a standard desktop process. Both can report TokenIsElevated == 0.
#[cfg(windows)]
fn integrity_level(process: HANDLE) -> Option<u32> {
    use windows::Win32::Security::{
        GetSidSubAuthority, GetSidSubAuthorityCount, IsValidSid, TokenIntegrityLevel,
        TOKEN_MANDATORY_LABEL,
    };
    unsafe {
        let mut token = HANDLE::default();
        OpenProcessToken(process, TOKEN_QUERY, &mut token).ok()?;
        // TOKEN_MANDATORY_LABEL followed by a variable-sized, OS-provided SID.
        // Storage is pointer-aligned and large enough for SECURITY_MAX_SID_SIZE.
        let mut buffer = [0usize; 32];
        let mut bytes = 0;
        let result = GetTokenInformation(
            token,
            TokenIntegrityLevel,
            Some(buffer.as_mut_ptr().cast()),
            std::mem::size_of_val(&buffer) as u32,
            &mut bytes,
        );
        let _ = CloseHandle(token);
        result.ok()?;
        let label = &*buffer.as_ptr().cast::<TOKEN_MANDATORY_LABEL>();
        let sid = label.Label.Sid;
        if sid.0.is_null() || !IsValidSid(sid).as_bool() {
            return None;
        }
        let count = *GetSidSubAuthorityCount(sid);
        Some(*GetSidSubAuthority(sid, u32::from(count.checked_sub(1)?)))
    }
}

pub(crate) fn current_integrity() -> Option<u32> {
    static LEVEL: std::sync::OnceLock<Option<u32>> = std::sync::OnceLock::new();
    *LEVEL.get_or_init(|| integrity_level(unsafe { GetCurrentProcess() }))
}

fn blocked_integrity(sender: Option<u32>, target: Option<u32>) -> bool {
    match (sender, target) {
        (Some(from), Some(to)) => from < to,
        _ => true,
    }
}

#[cfg(windows)]
pub fn is_current_process_elevated() -> bool {
    unsafe { is_process_handle_elevated(GetCurrentProcess()).unwrap_or(false) }
}

#[cfg(windows)]
pub fn is_hwnd_uipi_blocked(hwnd_raw: isize) -> bool {
    input_access_blocked(hwnd_raw, false)
}

#[cfg(windows)]
pub(crate) fn input_access_blocked(hwnd_raw: isize, diagnostic: bool) -> bool {
    let mut pid = 0u32;
    let sender = current_integrity();
    let mut target = None;
    let mut error = 0;
    let reason = unsafe {
        let hwnd = HWND(hwnd_raw as *mut core::ffi::c_void);
        if hwnd.is_invalid() || GetWindowThreadProcessId(hwnd, Some(&mut pid)) == 0 || pid == 0 {
            "invalid_window"
        } else if pid == std::process::id() {
            return false;
        } else {
            match OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid) {
                Ok(hproc) => {
                    target = integrity_level(hproc);
                    let _ = CloseHandle(hproc);
                    match (sender, target) {
                        (None, _) => "sender_unknown",
                        (_, None) => "target_token_unknown",
                        _ if blocked_integrity(sender, target) => "higher_integrity",
                        _ => "allowed",
                    }
                }
                Err(e) => {
                    error = e.code().0;
                    "process_unavailable"
                }
            }
        }
    };
    let blocked = reason != "allowed";
    if diagnostic || blocked {
        crate::agent::append_agent_log(&format!(
            "[input_access] reason={reason} sender={sender:?} target={target:?} error={error}"
        ));
    }
    blocked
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
    let hwnd = unsafe { WindowFromPoint(POINT { x, y }) };
    is_hwnd_uipi_blocked(hwnd.0 as isize)
}

pub(crate) const INPUT_RESTRICTED: &str =
    "目标窗口权限更高或无法核实，已停止输入。请在同一权限级别运行，或切换到引导模式。";

fn require_foreground_access() -> Result<(), String> {
    let foreground = unsafe { windows::Win32::UI::WindowsAndMessaging::GetForegroundWindow() };
    if is_hwnd_uipi_blocked(foreground.0 as isize) {
        return Err(INPUT_RESTRICTED.into());
    }
    Ok(())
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
pub(crate) fn foreground_process_exe() -> Option<String> {
    unsafe {
        let hwnd = windows::Win32::UI::WindowsAndMessaging::GetForegroundWindow();
        if hwnd.is_invalid() {
            return None;
        }
        let mut pid = 0u32;
        GetWindowThreadProcessId(hwnd, Some(&mut pid));
        if pid == 0 {
            return None;
        }
        let Ok(snap) = CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0) else {
            return None;
        };
        let mut entry = PROCESSENTRY32W {
            dwSize: std::mem::size_of::<PROCESSENTRY32W>() as u32,
            ..Default::default()
        };
        let mut found = None;
        if Process32FirstW(snap, &mut entry).is_ok() {
            loop {
                if entry.th32ProcessID == pid {
                    let end = entry
                        .szExeFile
                        .iter()
                        .position(|&c| c == 0)
                        .unwrap_or(entry.szExeFile.len());
                    let name = String::from_utf16_lossy(&entry.szExeFile[..end])
                        .trim()
                        .to_lowercase();
                    if !name.is_empty() {
                        found = Some(name);
                    }
                    break;
                }
                if Process32NextW(snap, &mut entry).is_err() {
                    break;
                }
            }
        }
        let _ = CloseHandle(snap);
        found
    }
}

#[cfg(not(windows))]
pub(crate) fn foreground_process_exe() -> Option<String> {
    None
}

#[cfg(windows)]
pub(crate) fn find_running_target_process(query: &str) -> Option<String> {
    // Generic duplicate-start guard: match running `<normalized_stem>.exe` without
    // hardcoding any application or game executable names.
    let stem: String = query
        .trim()
        .to_lowercase()
        .strip_suffix(".exe")
        .unwrap_or(&query.trim().to_lowercase())
        .chars()
        .filter(|c| c.is_ascii_alphanumeric())
        .collect();
    if stem.len() < 3 {
        return None;
    }
    let expected = format!("{stem}.exe");
    let procs = list_running_process_names();
    procs.into_iter().find(|p| p.to_lowercase() == expected)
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
pub(crate) fn open_file_explorer() -> Result<(), String> {
    let file: Vec<u16> = "explorer.exe\0".encode_utf16().collect();
    let verb: Vec<u16> = "open\0".encode_utf16().collect();
    let result = unsafe {
        ShellExecuteW(
            HWND::default(),
            PCWSTR(verb.as_ptr()),
            PCWSTR(file.as_ptr()),
            PCWSTR::null(),
            PCWSTR::null(),
            SW_SHOWNORMAL,
        )
    };
    if result.0 as isize <= 32 {
        return Err(format!("打开文件资源管理器失败 (code={})", result.0 as isize));
    }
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
pub fn send_mouse_move_rel(dx: i32, dy: i32, permit: &InputPermit) -> Result<(), String> {
    require_foreground_access()?;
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
        permit.check()?;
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
pub fn send_key_hold(key: &str, duration_ms: u64, permit: &InputPermit) -> Result<(), String> {
    permit.check()?;
    require_foreground_access()?;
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
    permit.check()?;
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
        permit.check()?; // KeyUpGuard still releases the held key on interruption.
        let step = 15.min(capped - elapsed);
        std::thread::sleep(std::time::Duration::from_millis(step));
        elapsed += step;
    }
    Ok(())
}

pub(crate) fn map_virtual_desktop_to_abs(
    x: i32,
    y: i32,
    vx: i32,
    vy: i32,
    vw: i32,
    vh: i32,
) -> (i32, i32) {
    let nx = (((x - vx) as f64) * 65535.0 / ((vw.max(1) - 1).max(1) as f64)).round() as i32;
    let ny = (((y - vy) as f64) * 65535.0 / ((vh.max(1) - 1).max(1) as f64)).round() as i32;
    (nx.clamp(0, 65535), ny.clamp(0, 65535))
}

#[cfg(windows)]
fn to_abs_virtual_coords(x: i32, y: i32) -> (i32, i32) {
    unsafe {
        let vx = GetSystemMetrics(SM_XVIRTUALSCREEN);
        let vy = GetSystemMetrics(SM_YVIRTUALSCREEN);
        let vw = GetSystemMetrics(SM_CXVIRTUALSCREEN).max(1);
        let vh = GetSystemMetrics(SM_CYVIRTUALSCREEN).max(1);
        map_virtual_desktop_to_abs(x, y, vx, vy, vw, vh)
    }
}

#[cfg(windows)]
pub fn send_mouse_move(x: i32, y: i32) -> Result<(), String> {
    if is_target_point_uipi_blocked(x, y) {
        return Err(INPUT_RESTRICTED.into());
    }
    verify_move(x, y, None)
}

const MOVE_UNVERIFIED: &str = "未确认光标到达目标，已停止操作。请检查桌面权限和鼠标接管状态。";
const CLICK_UNVERIFIED: &str = "点击已请求但未确认送达，已停止。请先核对界面，避免重复操作。";

fn verify_move(x: i32, y: i32, permit: Option<&InputPermit>) -> Result<(), String> {
    if !MOUSE_READY.load(Ordering::Acquire) {
        return Err("鼠标钩子不可用，请使用引导模式。".into());
    }
    let tag = MOVED.begin();
    if let Some(p) = permit { p.check()?; }
    inject_move(x, y, tag)?;
    // Allow the system to dispatch without re-injecting or overriding a takeover.
    let start = Instant::now();
    loop {
        if let Some(p) = permit {
            p.check()?;
        }
        if MOVED.seen(tag) && cursor_at((x, y), get_cursor_pos()) {
            check_cursor(x, y)?;
            MOVE_RECEIPTS.fetch_add(1, Ordering::Relaxed);
            return Ok(());
        }
        if start.elapsed() >= std::time::Duration::from_millis(50) {
            crate::agent::append_agent_log(&format!(
                "[input] discard=move_unverified hook_seen={} position_match={}",
                MOVED.seen(tag), cursor_at((x, y), get_cursor_pos())
            ));
            return Err(MOVE_UNVERIFIED.into());
        }
        std::thread::sleep(std::time::Duration::from_millis(3));
    }
}

fn inject_move(x: i32, y: i32, tag: usize) -> Result<(), String> {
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
                dwExtraInfo: tag,
            },
        },
    };
    let sent = unsafe { SendInput(&[input], std::mem::size_of::<INPUT>() as i32) };
    if sent == 0 {
        return Err("SendInput(mouse_move) 失败".to_string());
    }
    Ok(())
}

/// Deterministic quadratic Bézier trajectory shared between Win32 OS cursor motion
/// and the click-through Overlay visual trail so both glide together in real time.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CursorTrajectory {
    pub from_x: i32,
    pub from_y: i32,
    pub ctrl_x: i32,
    pub ctrl_y: i32,
    pub to_x: i32,
    pub to_y: i32,
    pub duration_ms: u64,
    pub steps: usize,
}

/// Minimum-jerk velocity profile (`10u³ - 15u⁴ + 6u⁵`) matching natural human pointer motion:
/// smooth launch, brisk mid-flight speed, and crisp deceleration onto the target.
pub fn minimum_jerk(u: f64) -> f64 {
    let u = u.clamp(0.0, 1.0);
    u * u * u * (10.0 + u * (-15.0 + 6.0 * u))
}

pub fn compute_cursor_trajectory(
    sx: i32,
    sy: i32,
    target_x: i32,
    target_y: i32,
) -> CursorTrajectory {
    let dx = (target_x - sx) as f64;
    let dy = (target_y - sy) as f64;
    let dist = dx.hypot(dy);
    if dist < 10.0 {
        return CursorTrajectory {
            from_x: sx,
            from_y: sy,
            ctrl_x: target_x,
            ctrl_y: target_y,
            to_x: target_x,
            to_y: target_y,
            duration_ms: 0,
            steps: 1,
        };
    }

    // Fast yet clearly visible natural glide: ~110ms for short moves, up to ~220ms across 4K/2K screens.
    let duration_ms = (90.0 + dist * 0.085).clamp(105.0, 220.0).round() as u64;
    let steps = (duration_ms / 5).clamp(18, 42) as usize;

    // Organic perpendicular arc (10..48px) so cursor motion looks genuinely human and fluid.
    let nx = -dy / dist;
    let ny = dx / dist;
    let arc_sign = if (sx.wrapping_add(target_y)) % 2 == 0 {
        1.0
    } else {
        -1.0
    };
    let arc_mag = (dist * 0.075).clamp(10.0, 48.0) * arc_sign;
    let ctrl_x = ((sx as f64) + dx * 0.5 + nx * arc_mag).round() as i32;
    let ctrl_y = ((sy as f64) + dy * 0.5 + ny * arc_mag).round() as i32;

    CursorTrajectory {
        from_x: sx,
        from_y: sy,
        ctrl_x,
        ctrl_y,
        to_x: target_x,
        to_y: target_y,
        duration_ms,
        steps,
    }
}

pub fn eval_trajectory_point(traj: &CursorTrajectory, u: f64) -> (i32, i32) {
    let t = minimum_jerk(u);
    let one_minus_t = 1.0 - t;
    let px = (one_minus_t * one_minus_t * (traj.from_x as f64)
        + 2.0 * one_minus_t * t * (traj.ctrl_x as f64)
        + t * t * (traj.to_x as f64))
        .round() as i32;
    let py = (one_minus_t * one_minus_t * (traj.from_y as f64)
        + 2.0 * one_minus_t * t * (traj.ctrl_y as f64)
        + t * t * (traj.to_y as f64))
        .round() as i32;
    (px, py)
}

/// Smooth human-like quadratic Bézier cursor glide with minimum-jerk pacing,
/// wall-clock synchronized to the Overlay visual trail and triggering UI hover states naturally.
#[cfg(windows)]
pub fn send_mouse_move_smooth(
    target_x: i32,
    target_y: i32,
    permit: Option<&InputPermit>,
) -> Result<(), String> {
    if let Some(p) = permit {
        p.check()?;
    }
    let (sx, sy) = get_cursor_pos();
    if is_target_point_uipi_blocked(target_x, target_y) {
        return Err(INPUT_RESTRICTED.into());
    }
    let traj = compute_cursor_trajectory(sx, sy, target_x, target_y);
    if traj.duration_ms == 0 {
        return verify_move(target_x, target_y, permit);
    }

    let started = std::time::Instant::now();
    let total = std::time::Duration::from_millis(traj.duration_ms);
    let mut last_pt = (sx, sy);

    loop {
        if let Some(p) = permit {
            p.check()?;
        }
        let elapsed = started.elapsed();
        if elapsed >= total {
            break;
        }
        let u = elapsed.as_secs_f64() / total.as_secs_f64();
        let pt = eval_trajectory_point(&traj, u);
        if pt != last_pt {
            inject_move(pt.0, pt.1, 0)?;
            last_pt = pt;
        }
        std::thread::sleep(std::time::Duration::from_millis(4));
    }

    verify_move(target_x, target_y, permit)?;
    // Brief hover settle so UI hover highlights / button hitboxes register before click
    std::thread::sleep(std::time::Duration::from_millis(18));
    Ok(())
}

#[cfg(windows)]
pub fn send_mouse_click(x: i32, y: i32, right_button: bool, double_click: bool) -> Result<(), String> {
    send_mouse_click_ex(x, y, right_button, double_click, false)
}

/// Extended click supporting `alt_hold` for 3D PC applications/games
/// where holding Left Alt unlocks & reveals the OS mouse cursor so HUD buttons can be clicked reliably.
#[cfg(windows)]
pub fn send_mouse_click_ex(
    x: i32,
    y: i32,
    right_button: bool,
    double_click: bool,
    alt_hold: bool,
) -> Result<(), String> {
    guarded_click(x, y, right_button, double_click, alt_hold, None, || true)
}

// A physical movement can occur while validating a target or waiting for UIA.
// Never press at the user's new cursor position.
#[cfg(windows)]
pub(crate) fn check_cursor(x: i32, y: i32) -> Result<(), String> {
    let mut point = POINT::default();
    unsafe { GetCursorPos(&mut point) }.map_err(|_| "stale_input")?;
    if !cursor_at((x, y), (point.x, point.y)) {
        crate::agent::append_agent_log("[input] discard=cursor_position_mismatch");
        return Err("stale_input".into());
    }
    Ok(())
}

fn cursor_at(expected: (i32, i32), actual: (i32, i32)) -> bool {
    expected.0.abs_diff(actual.0) <= 3 && expected.1.abs_diff(actual.1) <= 3
}

#[cfg(windows)]
pub fn guarded_click(
    x: i32,
    y: i32,
    right_button: bool,
    double_click: bool,
    alt_hold: bool,
    permit: Option<&InputPermit>,
    current: impl Fn() -> bool,
) -> Result<(), String> {
    #[cfg(feature = "desktop-bench")]
    crate::desktop_bench::check_click(x, y, right_button || alt_hold)?;
    if !current() {
        return Err("stale_input".into());
    }
    if let Some(p) = permit {
        p.check()?;
    }
    if is_target_point_uipi_blocked(x, y) {
        return Err(INPUT_RESTRICTED.into());
    }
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
        send_mouse_move_smooth(x, y, permit)?;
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
            if !current() { return Err("stale_input".into()); }
            let tag = PRESSED.begin();
            let down = INPUT {
                r#type: INPUT_MOUSE,
                Anonymous: INPUT_0 {
                    mi: MOUSEINPUT {
                        dx: 0,
                        dy: 0,
                        mouseData: 0,
                        dwFlags: down_flag,
                        time: 0,
                        dwExtraInfo: tag,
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
            check_cursor(x, y)?;
            #[cfg(feature = "desktop-bench")]
            crate::desktop_bench::check_click(x, y, right_button || alt_hold)?;
            if let Some(p) = permit {
                p.check()?;
            }
            let s1 = unsafe { SendInput(&[down], std::mem::size_of::<INPUT>() as i32) };
            std::thread::sleep(std::time::Duration::from_millis(28));
            let s2 = unsafe { SendInput(&[up], std::mem::size_of::<INPUT>() as i32) };
            if s1 != 1 || s2 != 1 || !PRESSED.seen(tag) {
                crate::agent::append_agent_log(&format!(
                    "[input] discard=click_unverified down={s1} up={s2} hook_seen={}",
                    PRESSED.seen(tag)
                ));
                // Delivery is ambiguous. Never turn this into an automatic retry.
                return Err(CLICK_UNVERIFIED.into());
            }
            CLICK_RECEIPTS.fetch_add(1, Ordering::Relaxed);
        }
        Ok(())
    })();

    if _alt_guard.is_some() {
        std::thread::sleep(std::time::Duration::from_millis(65));
    }

    click_res
}

#[cfg(windows)]
pub fn send_unicode_text(text: &str, permit: Option<&InputPermit>) -> Result<(), String> {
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
        require_foreground_access()?;
        if let Some(p) = permit {
            p.check()?;
        }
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
    permit: &InputPermit,
    current: impl Fn() -> bool,
) -> Result<(), String> {
    if !current() {
        return Err("stale_input".to_string());
    }
    if is_target_point_uipi_blocked(x1, y1) || is_target_point_uipi_blocked(x2, y2) {
        return Err(INPUT_RESTRICTED.into());
    }
    send_mouse_move_smooth(x1, y1, Some(permit))?;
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
    check_cursor(x1, y1)?;
    permit.check()?;
    let sent = unsafe { SendInput(&[down], std::mem::size_of::<INPUT>() as i32) };
    if sent == 0 {
        return Err("SendInput(drag down) 失败".to_string());
    }
    // RAII guard guarantees MOUSEEVENTF_LEFTUP is always sent even on cancel or move error.
    let _up_guard = MouseLeftUpGuard { active: true };
    std::thread::sleep(std::time::Duration::from_millis(45));
    send_mouse_move_smooth(x2, y2, Some(permit))?;
    permit.check()?;
    std::thread::sleep(std::time::Duration::from_millis(45));
    permit.check()
}

#[cfg(windows)]
pub fn send_mouse_scroll(
    x: i32,
    y: i32,
    delta: i32,
    permit: &InputPermit,
    current: impl Fn() -> bool,
) -> Result<(), String> {
    if is_target_point_uipi_blocked(x, y) {
        return Err(INPUT_RESTRICTED.into());
    }
    send_mouse_move_smooth(x, y, Some(permit))?;
    if !current() {
        return Err("stale_input".into());
    }
    check_cursor(x, y)?;
    permit.check()?;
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
pub fn send_hotkey_guarded(keys: &[String], permit: &InputPermit) -> Result<(), String> {
    permit.check()?;
    require_foreground_access()?;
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
        permit.check()?; // Dropping the guards releases any keys already pressed.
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
    use windows::Win32::UI::WindowsAndMessaging::{WM_KEYUP, WM_SYSKEYUP};
    let down = matches!(wparam.0 as u32, WM_KEYDOWN | WM_SYSKEYDOWN);
    if code >= 0 && (down || matches!(wparam.0 as u32, WM_KEYUP | WM_SYSKEYUP)) {
        let kb = &*(lparam.0 as *const KBDLLHOOKSTRUCT);
        let vk = kb.vkCode as u16;
        if vk == VK_ESCAPE.0 {
            thread_local! { static ESC: std::cell::RefCell<EscapeWatch> = Default::default(); }
            let generation = ESC_WATCH.load(Ordering::SeqCst);
            let pair = ESC.with_borrow_mut(|esc| {
                if generation != 0 && down && !esc.pair.down {
                    ESC_PRESSES.fetch_add(1, Ordering::Relaxed);
                }
                esc.sample(generation, down, kb.time)
            });
            if pair {
                request_escape_stop(generation, false);
            }
        }

        // Alt + Space global wake / toggle shortcut
        if down && vk == VK_SPACE.0 {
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
                            job_id: 0,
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
    use windows::Win32::UI::{
        Input::KeyboardAndMouse::VK_LBUTTON, WindowsAndMessaging::IsWindowVisible,
    };
    use windows::Win32::UI::WindowsAndMessaging::{WM_LBUTTONDOWN, WM_RBUTTONDOWN};
    if code >= 0 {
        let ms = &*(lparam.0 as *const MSLLHOOKSTRUCT);
        if ms.flags & LLMHF_INJECTED != 0 {
            match wparam.0 as u32 {
                WM_MOUSEMOVE => MOVED.observe(ms.dwExtraInfo),
                WM_LBUTTONDOWN | WM_RBUTTONDOWN => PRESSED.observe(ms.dwExtraInfo),
                _ => (),
            }
        }
    }
    let id = MOUSE_JOB.load(Ordering::SeqCst);
    if code >= 0 && wparam.0 as u32 == WM_MOUSEMOVE {
        if id == 0 {
            // Manual control can move the pointer a long way before Resume.
            MOTION.with_borrow_mut(|motion| motion.job = 0);
            return CallNextHookEx(None, code, wparam, lparam);
        }
        let ms = &*(lparam.0 as *const MSLLHOOKSTRUCT);
        let injected = (ms.flags & LLMHF_INJECTED) != 0;
        let hwnd = PILL_HWND.load(Ordering::Relaxed);
        let pill = if !injected && hwnd != 0 && IsWindowVisible(HWND(hwnd as *mut _)).as_bool() {
            get_window_rect(hwnd)
        } else {
            None
        };
        MOTION.with_borrow_mut(|motion| {
            if motion.job != id {
                *motion = MouseMotion {
                    job: id,
                    last: get_cursor_pos(),
                    ..Default::default()
                };
            }
            if !injected {
                if ms.time.wrapping_sub(motion.last_time) > 250 {
                    motion.travel = (0, 0);
                }
                motion.last_time = ms.time;
            }
            let dragging = !injected && GetAsyncKeyState(VK_LBUTTON.0 as i32) < 0;
            let moved = motion.moved(id, (ms.pt.x, ms.pt.y), injected, dragging, pill);
            if mouse_pending(id) {
                if !injected {
                    PILL_REACHED.store(if motion.over_pill { id } else { 0 }, Ordering::SeqCst);
                }
            } else if moved {
                // Fence SendInput here, before the dispatcher and UI have a chance to run.
                PILL_REACHED.store(0, Ordering::SeqCst);
                MOUSE_PENDING.store(id, Ordering::SeqCst);
                if let Some(tx) = HOOK_SENDER.get() {
                    let _ = tx.send(HookSignal {
                        job_id: id,
                        kind: "physical_mouse_override".into(),
                        detail: "检测到物理鼠标移动，正在核实是否移向指令条".into(),
                    });
                }
            }
        });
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
            // Stopping and releasing inputs must not wait on a WebView event.
            on_signal(&app_clone, sig.clone());
            if sig.kind == "double_esc" {
                ESC_HANDLED.fetch_add(1, Ordering::Relaxed);
            }
            let _ = app_clone.emit("hook-signal", &sig);
        }
    });

    // A registered low-level hook can be silent on some desktops. Only sample
    // VK_ESCAPE, and only while a task, voice session or confirmation is live.
    // The high bit reports the current state. No unreliable 'pressed since' bit.
    std::thread::spawn(|| {
        let _ = ESC_WATCH_THREAD.set(std::thread::current());
        let clock = Instant::now();
        let mut watch = EscapeWatch::default();
        loop {
            let generation = ESC_WATCH.load(Ordering::SeqCst);
            if generation == 0 || generation & STOP_BIT != 0 {
                watch = EscapeWatch::default();
                std::thread::park();
                continue;
            }
            let down = unsafe { GetAsyncKeyState(VK_ESCAPE.0 as i32) } < 0;
            if watch.sample(generation, down, clock.elapsed().as_millis() as u32) {
                request_escape_stop(generation, true);
            }
            std::thread::sleep(std::time::Duration::from_millis(8));
        }
    });

    // Dedicated Win32 message loop thread for WH_KEYBOARD_LL & WH_MOUSE_LL
    std::thread::spawn(move || unsafe {
        let hmod = GetModuleHandleW(None).unwrap_or_default();
        let kb_hook = SetWindowsHookExW(WH_KEYBOARD_LL, Some(keyboard_hook_proc), hmod, 0);
        let ms_hook = SetWindowsHookExW(WH_MOUSE_LL, Some(mouse_hook_proc), hmod, 0);
        crate::agent::append_agent_log(&format!(
            "[hooks] keyboard_registered={} mouse_registered={} keyboard_error={:?} mouse_error={:?}",
            kb_hook.is_ok(), ms_hook.is_ok(),
            kb_hook.as_ref().err().map(|e| e.code().0),
            ms_hook.as_ref().err().map(|e| e.code().0),
        ));
        if kb_hook.is_err() && ms_hook.is_err() {
            return;
        }

        KEYBOARD_READY.store(kb_hook.is_ok(), Ordering::Release);
        MOUSE_READY.store(ms_hook.is_ok(), Ordering::Release);
        let mut msg = MSG::default();
        while GetMessageW(&mut msg, HWND::default(), 0, 0).0 > 0 {
            let _ = TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }
        KEYBOARD_READY.store(false, Ordering::Release);
        MOUSE_READY.store(false, Ordering::Release);
        crate::agent::append_agent_log("[hooks] message_loop_ended");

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

    #[tokio::test]
    async fn hook_blocks_old_input_before_dispatch_and_pill_landing_wakes_waiters() {
        use crate::lifecycle::{Decision, Job};
        use std::sync::atomic::Ordering::SeqCst;
        let job = std::sync::Arc::new(Job::new());
        let decision = Decision::begin_with(&job, &(7, "editor".into()), None);
        let permit = decision.input_permit(&job);
        assert!(permit.current());
        super::MOUSE_PENDING.store(job.id, SeqCst);
        assert!(!permit.current());
        assert!(Job::new().valid(0));
        let landing = async {
            tokio::task::yield_now().await;
            super::PILL_REACHED.store(job.id, SeqCst);
            assert!(super::reached_pill(job.id));
            super::finish_mouse_gesture(job.id);
            job.mouse_settled();
        };
        let (waited, ()) = tokio::time::timeout(std::time::Duration::from_millis(250), async {
            tokio::join!(job.wait_for_resume(), landing)
        }).await.unwrap();
        assert!(waited);
        assert!(job.pause_reason().is_none());
        assert!(!super::mouse_pending(job.id));
        super::PILL_REACHED.store(0, SeqCst);
    }

    #[test]
    fn mouse_override_tracks_only_human_motion_and_exempts_the_live_pill() {
        assert_eq!(super::pill_distance((-470, 32), (-720, 15, -220, 69)), Some(0));
        assert_eq!(super::pill_distance((-220, 69), (-720, 15, -220, 69)), Some(2));
        assert_eq!(super::pill_distance((-470, 32), (0, 0, 0, 0)), None);
        let mut motion = super::MouseMotion::default();
        let pill = Some((-720, 15, -220, 69));
        let mut moved =
            |id, x, y, injected, dragging| motion.moved(id, (x, y), injected, dragging, pill);
        assert!(!moved(1, 450, 300, true, false));
        assert!(!moved(1, 458, 305, false, false));
        assert!(!moved(1, 100, 300, true, false));
        assert!(!moved(1, 110, 300, false, false));
        assert!(moved(1, 135, 300, false, false));
        assert!(!moved(1, -480, 40, false, false));
        assert!(!moved(1, 300, 200, false, true));
        assert!(!moved(1, 305, 205, false, false));
        assert!(!moved(2, 500, 500, false, false));
        assert!(moved(2, 580, 500, false, false));
        assert!(!moved(2, -260, 60, false, false));
    }

    #[test]
    fn hook_receipts_are_unique_and_cannot_be_reused() {
        let receipt = super::PointerReceipt::new();
        let first = receipt.begin();
        receipt.observe(0);
        assert!(!receipt.seen(first));
        receipt.observe(first);
        assert!(receipt.seen(first));
        let second = receipt.begin();
        receipt.observe(first);
        assert!(!receipt.seen(first));
        assert!(!receipt.seen(second));
        receipt.observe(second);
        assert!(receipt.seen(second));
        // Loss of a click receipt is terminal, not a reason to replay a click.
        assert!(!super::CLICK_UNVERIFIED.contains("SendInput"));
    }

    #[test]
    fn pending_stop_fences_input_before_dispatch_even_during_ui_refresh() {
        // The production hook state is process-global. Exercise it in one
        // filtered child rather than pausing unrelated concurrent unit tests.
        const CHILD: &str = "LITESKYDIVE_TEST_ESC_BARRIER";
        if std::env::var_os(CHILD).is_none() {
            let output = std::process::Command::new(std::env::current_exe().unwrap())
                .args(["--exact", "win_native::tests::pending_stop_fences_input_before_dispatch_even_during_ui_refresh"])
                .env(CHILD, "1")
                .output()
                .unwrap();
            assert!(output.status.success() && String::from_utf8_lossy(&output.stdout).contains("1 passed"),
                "{}", String::from_utf8_lossy(&output.stdout));
            return;
        }
        use crate::lifecycle::{Decision, Job};
        let (send, recv) = std::sync::mpsc::channel();
        super::HOOK_SENDER.set(send).unwrap();
        let first = std::sync::Arc::new(Job::new());
        let decision = Decision::begin_with(&first, &(11, "test".into()), None);
        let permit = decision.input_permit(&first);
        super::update_hook_flags(None, true, first.id);
        assert!(permit.current());
        super::request_escape_stop(first.id, false);
        assert!(!permit.current());
        super::update_hook_flags(Some(first.id), true, first.id);
        super::request_escape_stop(first.id, true);
        assert!(super::stop_pending_for(first.id));
        assert_eq!(recv.try_recv().unwrap().job_id, first.id);
        assert!(recv.try_recv().is_err());
        first.stop();
        super::consume_stop();
        let second = Job::new();
        super::update_hook_flags(None, true, second.id);
        super::request_escape_stop(first.id, true);
        assert!(second.valid(0));
        assert!(!permit.current());
        super::update_hook_flags(None, false, second.id);
        super::request_escape_stop(second.id, false);
        assert!(recv.try_recv().is_err());
    }

    #[test]
    fn escape_requires_two_presses_with_release_and_resets_when_disabled() {
        let mut esc = super::EscapePair::default();
        assert!(!esc.event(100, true, true));
        assert!(!esc.event(180, true, true)); // auto-repeat
        assert!(!esc.event(210, false, true));
        assert!(esc.event(520, true, true));
        assert!(!esc.event(530, false, true));
        assert!(!esc.event(540, true, true));
        assert!(!esc.event(550, false, true));
        assert!(!esc.event(961, true, true));
        assert!(!esc.event(971, false, false));
        assert!(!esc.event(980, true, true));
    }

    #[test]
    fn escape_fallback_ignores_holds_idle_and_presses_from_a_previous_task() {
        let mut watch = super::EscapeWatch::default();
        for t in 1..6 { assert!(!watch.sample(0, t % 2 == 1, t)); }
        assert!(!watch.sample(17, true, 20));
        assert!(!watch.sample(17, false, 35));
        assert!(!watch.sample(18, true, 89));
        for t in 90..200 { assert!(!watch.sample(18, true, t)); }
        assert!(!watch.sample(18, false, 210));
        assert!(watch.sample(18, true, 300));
        assert!(!watch.sample(18, true, 302));
    }

    #[test]
    fn escape_pair_survives_windows_tick_wrap_without_pairing_a_stale_press() {
        let mut esc = super::EscapePair::default();
        assert!(!esc.event(u32::MAX - 48, true, true));
        assert!(!esc.event(u32::MAX - 40, false, true));
        assert!(esc.event(41, true, true));
        assert!(!esc.event(60, false, true));
        assert!(!esc.event(80, true, true));
    }

    #[test]
    fn input_requires_known_equal_or_lower_integrity() {
        use super::blocked_integrity;
        assert!(blocked_integrity(Some(4096), Some(8192)));
        assert!(blocked_integrity(Some(8192), Some(12288)));
        assert!(!blocked_integrity(Some(8192), Some(8192)));
        assert!(!blocked_integrity(Some(12288), Some(8192)));
        assert!(blocked_integrity(None, Some(8192)));
        assert!(blocked_integrity(Some(8192), None));
        let level = super::current_integrity().expect("local process integrity");
        assert!(!blocked_integrity(Some(level), Some(level)));
    }

    #[test]
    fn a_successful_send_is_insufficient_when_the_pointer_did_not_move() {
        assert!(!super::cursor_at((1280, 400), (1680, 878)));
        assert!(super::cursor_at((1200, 800), (1202, 797)));
        assert!(!super::cursor_at((-640, 400), (-644, 400)));
    }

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
            exe_path: r"C:\Apps\GameAlpha\GameAlpha.exe".into(),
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
                exe_path: r"C:\Temp\GameAlpha.exe".into(),
                ..a.clone()
            }
        ));
    }

    #[test]
    fn multi_monitor_negative_offsets_map_and_resolve_accurately() {
        use super::{map_virtual_desktop_to_abs, resolve_target_monitor_from, MonitorInfo};
        let monitors = vec![
            MonitorInfo {
                index: 0,
                name: r"\\.\DISPLAY1".into(),
                is_primary: true,
                x: 0,
                y: 0,
                width: 2560,
                height: 1600,
            },
            MonitorInfo {
                index: 1,
                name: r"\\.\DISPLAY2".into(),
                is_primary: false,
                x: -1920,
                y: 0,
                width: 1920,
                height: 1080,
            },
            MonitorInfo {
                index: 2,
                name: r"\\.\DISPLAY3".into(),
                is_primary: false,
                x: 0,
                y: -1080,
                width: 1920,
                height: 1080,
            },
        ];

        // Primary fallback and explicit index
        assert_eq!(
            resolve_target_monitor_from(&monitors, "primary", None, (-500, 300)),
            monitors[0].rect()
        );
        assert_eq!(
            resolve_target_monitor_from(&monitors, "monitor:1", None, (100, 100)),
            monitors[1].rect()
        );
        assert_eq!(
            resolve_target_monitor_from(&monitors, "monitor:99", None, (100, 100)),
            monitors[0].rect()
        );

        // Active window spanning mostly onto left negative-X monitor (-1920..0)
        assert_eq!(
            resolve_target_monitor_from(&monitors, "active_window", Some((-1600, 100, -200, 900)), (500, 500)),
            monitors[1].rect()
        );
        // Active window on top negative-Y monitor (0..-1080)
        assert_eq!(
            resolve_target_monitor_from(&monitors, "active_window", Some((100, -900, 1400, -100)), (500, 500)),
            monitors[2].rect()
        );

        // Norm <-> physical round-trip on negative-offset monitors
        let left = monitors[1].rect();
        assert_eq!(left.norm_to_physical(0.0, 0.0), (-1920, 0));
        assert_eq!(left.norm_to_physical(500.0, 500.0), (-960, 540));
        assert_eq!(left.norm_to_physical(1000.0, 1000.0), (-1, 1079));
        assert_eq!(left.physical_to_norm(-960, 540), (500, 500));

        // Window clipping on negative-X monitor produces valid monitor-local coords
        assert_eq!(
            left.clip_window_local((-1600, 100, -200, 900)),
            Some((320, 100, 1720, 900))
        );
        assert_eq!(left.clip_window_local((100, 100, 800, 600)), None);

        // Virtual desktop absolute coordinates with negative origin (-1920, -1080), size 4480 x 2680
        let (ax0, ay0) = map_virtual_desktop_to_abs(-1920, -1080, -1920, -1080, 4480, 2680);
        assert_eq!((ax0, ay0), (0, 0));
        let (ax_mid, ay_mid) = map_virtual_desktop_to_abs(0, 0, -1920, -1080, 4480, 2680);
        assert!((ax_mid - 28093).abs() <= 2);
        assert!((ay_mid - 26419).abs() <= 2);
        let (ax_max, ay_max) = map_virtual_desktop_to_abs(2559, 1599, -1920, -1080, 4480, 2680);
        assert_eq!((ax_max, ay_max), (65535, 65535));
    }

    #[test]
    fn fast_cursor_trajectory_is_bounded_and_curved() {
        use super::{compute_cursor_trajectory, eval_trajectory_point};
        let short = compute_cursor_trajectory(100, 200, 102, 201);
        assert_eq!(short.duration_ms, 0);
        assert_eq!(eval_trajectory_point(&short, 1.0), (102, 201));

        let traj = compute_cursor_trajectory(100, 200, 1100, 700);
        assert!((105..=220).contains(&traj.duration_ms));
        assert_eq!(eval_trajectory_point(&traj, 0.0), (100, 200));
        assert_eq!(eval_trajectory_point(&traj, 1.0), (1100, 700));
        // Midpoint deviates organically from the straight midpoint (600, 450)
        assert_ne!(eval_trajectory_point(&traj, 0.5), (600, 450));
    }
}
