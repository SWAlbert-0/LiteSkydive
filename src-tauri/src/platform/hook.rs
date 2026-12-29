use serde::{Deserialize, Serialize};
use std::sync::atomic::{AtomicBool, AtomicI32, AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, OnceLock};
use std::thread;
use std::time::{Duration, Instant};
use tokio::sync::mpsc::UnboundedSender;

use crate::platform::input::{release_all_held_keys, AI_INJECTED_EXTRA_INFO};

const DOUBLE_ESC_WINDOW_MS: u64 = 420;
const MOUSE_OVERRIDE_THRESHOLD_PX: i32 = 48;

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct HookSignal {
    pub kind: String,
    pub detail: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct HookStatusSnapshot {
    pub keyboard_registered: bool,
    pub mouse_registered: bool,
    pub esc_presses: u64,
    pub esc_pairs: u64,
    pub esc_polled: u64,
    pub esc_handled: u64,
    pub move_receipts: u64,
    pub click_receipts: u64,
}

#[derive(Debug, Clone)]
pub enum HookEvent {
    DoubleEscEmergencyStop { source: &'static str },
    HumanTakeover { detail: String },
    HumanActivity,
    Diagnostic(HookSignal),
}

pub struct HookControl {
    pub armed_for_stop: AtomicBool,
    pub armed_for_takeover: AtomicBool,
    pub double_esc_enabled: AtomicBool,
    pub physical_mouse_override: AtomicBool,

    keyboard_registered: AtomicBool,
    mouse_registered: AtomicBool,
    esc_presses: AtomicU64,
    esc_pairs: AtomicU64,
    esc_polled: AtomicU64,
    esc_handled: AtomicU64,
    move_receipts: AtomicU64,
    click_receipts: AtomicU64,

    // Monotonic ms epoch anchor for lock-free double-Esc & activity timestamps
    last_esc_ms: AtomicU64,
    esc_is_down: AtomicBool,
    last_human_activity_ms: AtomicU64,

    // Mouse-move debounce anchor
    anchor_x: AtomicI32,
    anchor_y: AtomicI32,
    anchor_ms: AtomicU64,
    last_move_x: AtomicI32,
    last_move_y: AtomicI32,

    hook_thread_id: AtomicU32,
    tx: UnboundedSender<HookEvent>,
}

static GLOBAL_HOOK_CTRL: OnceLock<Arc<HookControl>> = OnceLock::new();
static MONOTONIC_EPOCH: OnceLock<Instant> = OnceLock::new();
static HOOK_INTERRUPT_EPOCH: AtomicU64 = AtomicU64::new(0);
/// Incremented when physical keyboard/click input targets an external (non-LiteSkydive) window.
/// Used during high-risk confirmation to detect same-window chat/tab switches without
/// false-triggering when the user moves/clicks on LiteSkydive's own Pill card (P0-01).
static EXTERNAL_INPUT_EPOCH: AtomicU64 = AtomicU64::new(0);

/// Monotonic atomic counter incremented synchronously inside OS low-level hook callbacks
/// whenever double-Esc emergency stop or armed human takeover fires (P0-02 fast cancel).
pub fn global_interrupt_epoch() -> u64 {
    HOOK_INTERRUPT_EPOCH.load(Ordering::Acquire)
}

/// Monotonic atomic counter incremented on physical clicks/keys targeting external (non-self) windows.
pub fn global_external_input_epoch() -> u64 {
    EXTERNAL_INPUT_EPOCH.load(Ordering::Acquire)
}

#[cfg(windows)]
fn is_external_foreground_window() -> bool {
    use windows::Win32::UI::WindowsAndMessaging::{GetForegroundWindow, GetWindowThreadProcessId};
    unsafe {
        let hwnd = GetForegroundWindow();
        if hwnd.0.is_null() {
            return false;
        }
        let mut pid = 0u32;
        GetWindowThreadProcessId(hwnd, Some(&mut pid));
        pid != 0 && pid != std::process::id()
    }
}

#[cfg(windows)]
fn is_external_point(pt: windows::Win32::Foundation::POINT) -> bool {
    use windows::Win32::UI::WindowsAndMessaging::{GetWindowThreadProcessId, WindowFromPoint};
    unsafe {
        let hwnd = WindowFromPoint(pt);
        if hwnd.0.is_null() {
            return false;
        }
        let mut pid = 0u32;
        GetWindowThreadProcessId(hwnd, Some(&mut pid));
        pid != 0 && pid != std::process::id()
    }
}

fn now_ms() -> u64 {
    let epoch = MONOTONIC_EPOCH.get_or_init(Instant::now);
    epoch.elapsed().as_millis() as u64
}

impl HookControl {
    pub fn snapshot(&self) -> HookStatusSnapshot {
        HookStatusSnapshot {
            keyboard_registered: self.keyboard_registered.load(Ordering::Relaxed),
            mouse_registered: self.mouse_registered.load(Ordering::Relaxed),
            esc_presses: self.esc_presses.load(Ordering::Relaxed),
            esc_pairs: self.esc_pairs.load(Ordering::Relaxed),
            esc_polled: self.esc_polled.load(Ordering::Relaxed),
            esc_handled: self.esc_handled.load(Ordering::Relaxed),
            move_receipts: self.move_receipts.load(Ordering::Relaxed),
            click_receipts: self.click_receipts.load(Ordering::Relaxed),
        }
    }

    pub fn is_restricted_input(&self) -> bool {
        !self.keyboard_registered.load(Ordering::Relaxed)
            || !self.mouse_registered.load(Ordering::Relaxed)
    }

    pub fn record_esc_handled(&self) {
        self.esc_handled.fetch_add(1, Ordering::Relaxed);
    }

    pub fn ms_since_last_human_activity(&self) -> u64 {
        let last = self.last_human_activity_ms.load(Ordering::Relaxed);
        if last == 0 {
            return u64::MAX;
        }
        now_ms().saturating_sub(last)
    }

    pub fn mark_human_activity(&self) {
        self.last_human_activity_ms.store(now_ms(), Ordering::Relaxed);
    }

    pub fn reset_mouse_anchor(&self) {
        self.anchor_ms.store(0, Ordering::Relaxed);
    }

    pub fn shutdown(&self) {
        #[cfg(windows)]
        {
            use windows::Win32::Foundation::{LPARAM, WPARAM};
            use windows::Win32::UI::WindowsAndMessaging::{PostThreadMessageW, WM_QUIT};
            let tid = self.hook_thread_id.load(Ordering::Relaxed);
            if tid != 0 {
                unsafe {
                    let _ = PostThreadMessageW(tid, WM_QUIT, WPARAM(0), LPARAM(0));
                }
            }
        }
    }
}

/// Checks if any physical mouse button or common keyboard key is currently pressed down.
/// Used to enforce idle auto-resume safety invariant #3 ("无物理按键按住").
#[cfg(windows)]
pub fn any_physical_key_held() -> bool {
    use windows::Win32::UI::Input::KeyboardAndMouse::GetAsyncKeyState;

    // Mouse buttons + modifiers + printable keys + Enter/Space/Arrows
    const CHECK_VKS: &[i32] = &[
        0x01, 0x02, 0x04, // LButton, RButton, MButton
        0x08, 0x09, 0x0D, 0x10, 0x11, 0x12, 0x1B, 0x20, // BS, Tab, Enter, Shift, Ctrl, Alt, Esc, Space
        0x25, 0x26, 0x27, 0x28, // Arrows
        0x5B, 0x5C, // Win keys
    ];
    unsafe {
        for &vk in CHECK_VKS {
            if (GetAsyncKeyState(vk) as u16 & 0x8000) != 0 {
                return true;
            }
        }
        for vk in 0x30..=0x5A {
            if (GetAsyncKeyState(vk) as u16 & 0x8000) != 0 {
                return true;
            }
        }
    }
    false
}

#[cfg(not(windows))]
pub fn any_physical_key_held() -> bool {
    false
}

/// Installs global Windows low-level keyboard and mouse hooks on a dedicated message-loop thread.
/// Also starts a lightweight fallback Esc poller if `WH_KEYBOARD_LL` fails to register.
pub fn start_hooks(
    tx: UnboundedSender<HookEvent>,
    double_esc_enabled: bool,
    physical_mouse_override: bool,
) -> Arc<HookControl> {
    let _ = MONOTONIC_EPOCH.get_or_init(Instant::now);

    let ctrl = Arc::new(HookControl {
        armed_for_stop: AtomicBool::new(false),
        armed_for_takeover: AtomicBool::new(false),
        double_esc_enabled: AtomicBool::new(double_esc_enabled),
        physical_mouse_override: AtomicBool::new(physical_mouse_override),
        keyboard_registered: AtomicBool::new(false),
        mouse_registered: AtomicBool::new(false),
        esc_presses: AtomicU64::new(0),
        esc_pairs: AtomicU64::new(0),
        esc_polled: AtomicU64::new(0),
        esc_handled: AtomicU64::new(0),
        move_receipts: AtomicU64::new(0),
        click_receipts: AtomicU64::new(0),
        last_esc_ms: AtomicU64::new(0),
        esc_is_down: AtomicBool::new(false),
        last_human_activity_ms: AtomicU64::new(0),
        anchor_x: AtomicI32::new(0),
        anchor_y: AtomicI32::new(0),
        anchor_ms: AtomicU64::new(0),
        last_move_x: AtomicI32::new(0),
        last_move_y: AtomicI32::new(0),
        hook_thread_id: AtomicU32::new(0),
        tx,
    });

    let _ = GLOBAL_HOOK_CTRL.set(ctrl.clone());

    #[cfg(windows)]
    {
        let (ready_tx, ready_rx) = std::sync::mpsc::channel::<()>();
        let thread_ctrl = ctrl.clone();

        thread::Builder::new()
            .name("liteskydive-ll-hooks".to_string())
            .spawn(move || {
                use windows::Win32::Foundation::HMODULE;
                use windows::Win32::System::LibraryLoader::GetModuleHandleW;
                use windows::Win32::System::Threading::GetCurrentThreadId;
                use windows::Win32::UI::WindowsAndMessaging::{
                    DispatchMessageW, GetMessageW, SetWindowsHookExW, TranslateMessage,
                    UnhookWindowsHookEx, MSG, WH_KEYBOARD_LL, WH_MOUSE_LL,
                };

                unsafe {
                    thread_ctrl
                        .hook_thread_id
                        .store(GetCurrentThreadId(), Ordering::Relaxed);

                    let hmod: HMODULE = GetModuleHandleW(None).unwrap_or_default();
                    let kb_hook = SetWindowsHookExW(
                        WH_KEYBOARD_LL,
                        Some(keyboard_hook_proc),
                        hmod,
                        0,
                    );
                    if let Err(ref e) = kb_hook {
                        tracing::warn!("WH_KEYBOARD_LL 注册失败: {e}");
                    }
                    let mouse_hook = SetWindowsHookExW(
                        WH_MOUSE_LL,
                        Some(mouse_hook_proc),
                        hmod,
                        0,
                    );
                    if let Err(ref e) = mouse_hook {
                        tracing::warn!("WH_MOUSE_LL 注册失败: {e}");
                    }

                    thread_ctrl
                        .keyboard_registered
                        .store(kb_hook.is_ok(), Ordering::Relaxed);
                    thread_ctrl
                        .mouse_registered
                        .store(mouse_hook.is_ok(), Ordering::Relaxed);

                    let _ = ready_tx.send(());

                    let mut msg = MSG::default();
                    while GetMessageW(&mut msg, None, 0, 0).as_bool() {
                        let _ = TranslateMessage(&msg);
                        DispatchMessageW(&msg);
                    }

                    if let Ok(h) = kb_hook {
                        let _ = UnhookWindowsHookEx(h);
                    }
                    if let Ok(h) = mouse_hook {
                        let _ = UnhookWindowsHookEx(h);
                    }
                }
            })
            .ok();

        let _ = ready_rx.recv_timeout(Duration::from_millis(500));

        // Restricted-input fallback Esc poller when WH_KEYBOARD_LL is unavailable.
        if !ctrl.keyboard_registered.load(Ordering::Relaxed) {
            let poll_ctrl = ctrl.clone();
            thread::Builder::new()
                .name("liteskydive-esc-poller".to_string())
                .spawn(move || fallback_esc_poll_loop(poll_ctrl))
                .ok();
        }
    }

    ctrl
}

#[cfg(windows)]
fn fallback_esc_poll_loop(ctrl: Arc<HookControl>) {
    use windows::Win32::UI::Input::KeyboardAndMouse::GetAsyncKeyState;
    let mut was_down = false;
    let mut last_press_ms = 0u64;

    loop {
        thread::sleep(Duration::from_millis(25));
        if !ctrl.armed_for_stop.load(Ordering::Relaxed)
            || !ctrl.double_esc_enabled.load(Ordering::Relaxed)
        {
            was_down = false;
            continue;
        }
        let is_down = unsafe { (GetAsyncKeyState(0x1B) as u16 & 0x8000) != 0 };
        if is_down && !was_down {
            let t = now_ms();
            ctrl.esc_polled.fetch_add(1, Ordering::Relaxed);
            if last_press_ms != 0 && t.saturating_sub(last_press_ms) <= DOUBLE_ESC_WINDOW_MS {
                last_press_ms = 0;
                ctrl.esc_pairs.fetch_add(1, Ordering::Relaxed);
                HOOK_INTERRUPT_EPOCH.fetch_add(1, Ordering::Release);
                release_all_held_keys();
                let _ = ctrl
                    .tx
                    .send(HookEvent::DoubleEscEmergencyStop { source: "polled" });
            } else {
                last_press_ms = t;
            }
        }
        was_down = is_down;
    }
}

#[cfg(windows)]
unsafe extern "system" fn keyboard_hook_proc(
    code: i32,
    wparam: windows::Win32::Foundation::WPARAM,
    lparam: windows::Win32::Foundation::LPARAM,
) -> windows::Win32::Foundation::LRESULT {
    use windows::Win32::UI::WindowsAndMessaging::{
        CallNextHookEx, HHOOK, KBDLLHOOKSTRUCT, WM_KEYDOWN, WM_KEYUP, WM_SYSKEYDOWN, WM_SYSKEYUP,
    };

    if code >= 0 {
        if let Some(ctrl) = GLOBAL_HOOK_CTRL.get() {
            let kb = &*(lparam.0 as *const KBDLLHOOKSTRUCT);
            let is_ai = kb.dwExtraInfo == AI_INJECTED_EXTRA_INFO;
            let msg = wparam.0 as u32;

            if !is_ai {
                let is_down = msg == WM_KEYDOWN || msg == WM_SYSKEYDOWN;
                let is_up = msg == WM_KEYUP || msg == WM_SYSKEYUP;

                if kb.vkCode == 0x1B {
                    // VK_ESCAPE — never swallow single Esc; detect physical double-Esc within 420ms.
                    if is_up {
                        ctrl.esc_is_down.store(false, Ordering::Relaxed);
                    } else if is_down && !ctrl.esc_is_down.swap(true, Ordering::Relaxed) {
                        if ctrl.armed_for_stop.load(Ordering::Relaxed) {
                            let t = now_ms();
                            ctrl.esc_presses.fetch_add(1, Ordering::Relaxed);
                            let prev = ctrl.last_esc_ms.swap(t, Ordering::Relaxed);
                            if ctrl.double_esc_enabled.load(Ordering::Relaxed)
                                && prev != 0
                                && t.saturating_sub(prev) <= DOUBLE_ESC_WINDOW_MS
                            {
                                ctrl.last_esc_ms.store(0, Ordering::Relaxed);
                                ctrl.esc_pairs.fetch_add(1, Ordering::Relaxed);
                                HOOK_INTERRUPT_EPOCH.fetch_add(1, Ordering::Release);
                                release_all_held_keys();
                                let _ = ctrl
                                    .tx
                                    .send(HookEvent::DoubleEscEmergencyStop { source: "hook" });
                            } else {
                                let _ = ctrl.tx.send(HookEvent::Diagnostic(HookSignal {
                                    kind: "esc".to_string(),
                                    detail: "检测到物理 Esc 按下（已透传）".to_string(),
                                }));
                            }
                        }
                    }
                } else if is_down {
                    ctrl.mark_human_activity();
                    if is_external_foreground_window() {
                        EXTERNAL_INPUT_EPOCH.fetch_add(1, Ordering::Release);
                    }
                    let _ = ctrl.tx.send(HookEvent::HumanActivity);
                    if ctrl.armed_for_takeover.load(Ordering::Relaxed) {
                        HOOK_INTERRUPT_EPOCH.fetch_add(1, Ordering::Release);
                        let _ = ctrl.tx.send(HookEvent::HumanTakeover {
                            detail: format!("物理按键接管 (vk=0x{:02X})", kb.vkCode),
                        });
                    }
                }
            }
        }
    }

    CallNextHookEx(HHOOK::default(), code, wparam, lparam)
}

#[cfg(windows)]
unsafe extern "system" fn mouse_hook_proc(
    code: i32,
    wparam: windows::Win32::Foundation::WPARAM,
    lparam: windows::Win32::Foundation::LPARAM,
) -> windows::Win32::Foundation::LRESULT {
    use windows::Win32::UI::WindowsAndMessaging::{
        CallNextHookEx, HHOOK, MSLLHOOKSTRUCT, WM_LBUTTONDOWN, WM_MBUTTONDOWN, WM_MOUSEHWHEEL,
        WM_MOUSEMOVE, WM_MOUSEWHEEL, WM_RBUTTONDOWN,
    };

    if code >= 0 {
        if let Some(ctrl) = GLOBAL_HOOK_CTRL.get() {
            let ms = &*(lparam.0 as *const MSLLHOOKSTRUCT);
            let is_ai = ms.dwExtraInfo == AI_INJECTED_EXTRA_INFO;
            let msg = wparam.0 as u32;

            if is_ai {
                if msg == WM_MOUSEMOVE {
                    ctrl.move_receipts.fetch_add(1, Ordering::Relaxed);
                } else if matches!(msg, WM_LBUTTONDOWN | WM_RBUTTONDOWN | WM_MBUTTONDOWN) {
                    ctrl.click_receipts.fetch_add(1, Ordering::Relaxed);
                }
            } else {
                let is_click_or_wheel = matches!(
                    msg,
                    WM_LBUTTONDOWN | WM_RBUTTONDOWN | WM_MBUTTONDOWN | WM_MOUSEWHEEL | WM_MOUSEHWHEEL
                );

                if is_click_or_wheel {
                    ctrl.mark_human_activity();
                    if matches!(msg, WM_LBUTTONDOWN | WM_RBUTTONDOWN | WM_MBUTTONDOWN)
                        && is_external_point(ms.pt)
                    {
                        EXTERNAL_INPUT_EPOCH.fetch_add(1, Ordering::Release);
                    }
                    let _ = ctrl.tx.send(HookEvent::HumanActivity);
                    if ctrl.armed_for_takeover.load(Ordering::Relaxed) {
                        HOOK_INTERRUPT_EPOCH.fetch_add(1, Ordering::Release);
                        let _ = ctrl.tx.send(HookEvent::HumanTakeover {
                            detail: "物理鼠标点击/滚轮接管".to_string(),
                        });
                    }
                } else if msg == WM_MOUSEMOVE {
                    // Refresh human activity on real physical pointer movement (>= 4px)
                    // so slow movement during takeover pause never falsely triggers idle resume (P0-04).
                    let prev_mx = ctrl.last_move_x.load(Ordering::Relaxed);
                    let prev_my = ctrl.last_move_y.load(Ordering::Relaxed);
                    if (ms.pt.x - prev_mx).abs() + (ms.pt.y - prev_my).abs() >= 4 {
                        ctrl.last_move_x.store(ms.pt.x, Ordering::Relaxed);
                        ctrl.last_move_y.store(ms.pt.y, Ordering::Relaxed);
                        ctrl.mark_human_activity();
                    }

                    let t = now_ms();
                    let prev_t = ctrl.anchor_ms.load(Ordering::Relaxed);
                    if prev_t == 0 || t.saturating_sub(prev_t) > 260 {
                        ctrl.anchor_x.store(ms.pt.x, Ordering::Relaxed);
                        ctrl.anchor_y.store(ms.pt.y, Ordering::Relaxed);
                        ctrl.anchor_ms.store(t, Ordering::Relaxed);
                    } else {
                        let dx = (ms.pt.x - ctrl.anchor_x.load(Ordering::Relaxed)).abs();
                        let dy = (ms.pt.y - ctrl.anchor_y.load(Ordering::Relaxed)).abs();
                        if dx + dy >= MOUSE_OVERRIDE_THRESHOLD_PX {
                            ctrl.anchor_x.store(ms.pt.x, Ordering::Relaxed);
                            ctrl.anchor_y.store(ms.pt.y, Ordering::Relaxed);
                            ctrl.anchor_ms.store(t, Ordering::Relaxed);
                            ctrl.mark_human_activity();
                            let _ = ctrl.tx.send(HookEvent::HumanActivity);

                            if ctrl.armed_for_takeover.load(Ordering::Relaxed)
                                && ctrl.physical_mouse_override.load(Ordering::Relaxed)
                            {
                                HOOK_INTERRUPT_EPOCH.fetch_add(1, Ordering::Release);
                                let _ = ctrl.tx.send(HookEvent::HumanTakeover {
                                    detail: format!("物理鼠标大幅移动接管 (Δ={}px)", dx + dy),
                                });
                            }
                        }
                    }
                }
            }
        }
    }

    CallNextHookEx(HHOOK::default(), code, wparam, lparam)
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::sync::mpsc;

    #[test]
    fn low_level_hooks_register_and_count_ai_mouse_move() {
        let (tx, _rx) = mpsc::unbounded_channel();
        let ctrl = start_hooks(tx, true, true);
        let before = ctrl.snapshot();
        assert!(before.keyboard_registered, "WH_KEYBOARD_LL should register");
        assert!(before.mouse_registered, "WH_MOUSE_LL should register");

        // Send tiny AI-tagged relative move (+1,0) then (-1,0) so cursor returns to start,
        // and verify WH_MOUSE_LL observes `AI_INJECTED_EXTRA_INFO`.
        crate::platform::input::move_mouse_relative(1, 0).expect("move_mouse_relative +1");
        crate::platform::input::move_mouse_relative(-1, 0).expect("move_mouse_relative -1");
        thread::sleep(Duration::from_millis(120));
        let after = ctrl.snapshot();
        ctrl.shutdown();
        eprintln!(
            "hook test: kb={} mouse={} move_receipts {} -> {}",
            after.keyboard_registered,
            after.mouse_registered,
            before.move_receipts,
            after.move_receipts
        );
        assert!(
            after.move_receipts > before.move_receipts,
            "WH_MOUSE_LL should observe AI_INJECTED_EXTRA_INFO on SendInput move"
        );
    }
}
