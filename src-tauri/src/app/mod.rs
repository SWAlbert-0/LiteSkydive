use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use serde::{Deserialize, Serialize};
use tauri::menu::{CheckMenuItem, Menu, MenuItem, PredefinedMenuItem};
use tauri::tray::{MouseButton, MouseButtonState, TrayIconBuilder, TrayIconEvent};
use tauri::{
    AppHandle, Emitter, LogicalSize, Manager, PhysicalPosition, PhysicalSize, State, WindowEvent,
};
use tokio::sync::mpsc;

use crate::agent::runner::{self, RunnerCommand};
use crate::agent::{
    AgentController, HighlightBox, OverlayDirective, PointerTrailPayload, RuntimeState,
};
use crate::config::{self, AppConfig};
use crate::memory::{
    self, dreaming::OrganizeResult, MemoryOverview, PlaybookEntry, PlaybookMap, UserPreference,
    WorkflowEntry,
};
use crate::model::{self, ConnectionTestResult};
use crate::platform::capture::{self, CaptureResult, MonitorInfo};
use crate::platform::hook::{self, HookControl, HookEvent, HookStatusSnapshot};
use crate::platform::input::{self, CursorTrail};
use crate::platform::privilege;
use crate::platform::window;
use crate::telemetry::{self, UsageStatsSnapshot};

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AnswerCardPayload {
    pub visible: bool,
    pub title: String,
    pub content: String,
    pub font_color: String,
    pub bg_mode: String,
    pub updated_at: u64,
}

impl AnswerCardPayload {
    fn from_config(cfg: &AppConfig) -> Self {
        Self {
            visible: false,
            title: String::new(),
            content: String::new(),
            font_color: cfg.answer_font_color.clone(),
            bg_mode: cfg.answer_bg_mode.clone(),
            updated_at: 0,
        }
    }
}

pub struct AppState {
    pub config: Mutex<AppConfig>,
    pub agent: Arc<AgentController>,
    pub hooks: Arc<HookControl>,
    pub overlay_generation: AtomicU64,
    pub overlay_lock: Mutex<()>,
    /// Monotonic revision watermark preventing any delayed out-of-order broadcast from
    /// overwriting newer `RuntimeState` or disarming hooks (P0-04).
    pub last_broadcast_revision: AtomicU64,
    pub active_runner_tx: Mutex<Option<(u64, mpsc::UnboundedSender<RunnerCommand>)>>,
    pub privacy_tray_item: Mutex<Option<CheckMenuItem<tauri::Wry>>>,
    pub answer_card: Mutex<AnswerCardPayload>,
    pub answer_positioned: AtomicBool,
}

fn send_runner_cmd(state: &AppState, cmd: RunnerCommand) {
    if let Ok(guard) = state.active_runner_tx.lock() {
        if let Some((_, tx)) = guard.as_ref() {
            let _ = tx.send(cmd);
        }
    }
}

pub fn broadcast_runtime_state_ext(app: &AppHandle, rt: &RuntimeState) {
    let state = app.state::<AppState>();
    broadcast_runtime_state(app, &state, rt);
}

pub fn show_pill_ext(app: &AppHandle, focus_input: bool) {
    let state = app.state::<AppState>();
    show_pill_internal(app, &state, focus_input);
}

pub fn show_overlay_ext(
    app: &AppHandle,
    cfg: &AppConfig,
    directive: &OverlayDirective,
) -> Result<(MonitorInfo, u64), String> {
    let state = app.state::<AppState>();
    show_overlay_internal(app, &state, cfg, directive)
}

pub fn hide_overlay_ext(app: &AppHandle, cfg: &AppConfig) {
    let state = app.state::<AppState>();
    hide_overlay_internal(app, &state, cfg);
}

pub fn hide_overlay_if_gen_ext(app: &AppHandle, cfg: &AppConfig, expected_gen: u64) {
    let state = app.state::<AppState>();
    hide_overlay_if_generation(app, &state, cfg, expected_gen);
}

pub fn is_answer_card_visible_ext(app: &AppHandle) -> bool {
    let state = app.state::<AppState>();
    let visible = state.answer_card.lock().unwrap().visible;
    visible
}

/// Temporarily hides the Answer Card window right before executing physical desktop actions
/// (P1-03) so a capture-excluded Answer Card can never physically intercept mouse clicks or
/// `WindowFromPoint`, while preserving its last displayed text & settings in memory.
pub fn hide_answer_card_for_action_ext(app: &AppHandle) {
    let state = app.state::<AppState>();
    let payload = {
        let mut card = state.answer_card.lock().unwrap();
        if !card.visible {
            return;
        }
        card.visible = false;
        card.clone()
    };
    if let Some(ans) = app.get_webview_window("answer") {
        if let Some(hwnd) = hwnd_of(&ans) {
            window::hide_window_native(hwnd);
        }
        let _ = ans.hide();
    }
    let _ = app.emit_to("answer", "answer-card", &payload);
}

/// Persists `answer_font_color` to disk FIRST before committing memory state & emitting
/// `"config-updated"` (P2-03). Returns `Ok(normalized_hex)` on disk commit success.
pub fn persist_answer_font_color_ext(app: &AppHandle, color_hex: &str) -> Result<String, String> {
    let sanitized = config::sanitize_answer_color(color_hex)
        .ok_or_else(|| format!("不支持的颜色格式: {color_hex}"))?;
    let state = app.state::<AppState>();
    let updated_cfg = {
        let mut cfg = state.config.lock().unwrap();
        if cfg.answer_font_color == sanitized {
            return Ok(sanitized);
        }
        let mut next = cfg.clone();
        next.answer_font_color = sanitized.clone();
        config::save_config(&next)?;
        *cfg = next.clone();
        next
    };
    let _ = app.emit("config-updated", &updated_cfg);
    Ok(sanitized)
}

/// Shows or updates the ultra-minimal on-screen Answer Card (strictly for inquiry/Q&A
/// responses or AI-driven font color changes).
/// - When `font_color_override` is valid, persists it to disk BEFORE committing memory state (P2-03).
/// - Returns `Err(msg)` ONLY if persistence of a new font color failed (card still renders the color
///   for this session while caller can surface a non-fatal persistence warning).
pub fn show_answer_card_ext(
    app: &AppHandle,
    title: &str,
    content: &str,
    font_color_override: Option<&str>,
    keep_content: bool,
) -> Result<(), String> {
    let state = app.state::<AppState>();
    let sanitized_override = font_color_override.and_then(config::sanitize_answer_color);
    let mut persist_err: Option<String> = None;

    if let Some(ref color) = sanitized_override {
        if let Err(e) = persist_answer_font_color_ext(app, color) {
            tracing::warn!("持久化回答框字体颜色失败: {e}");
            persist_err = Some(e);
        }
    }

    let cfg_snapshot = state.config.lock().unwrap().clone();
    let effective_color = sanitized_override.unwrap_or_else(|| cfg_snapshot.answer_font_color.clone());

    let now_ms = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0);

    let payload = {
        let mut card = state.answer_card.lock().unwrap();
        let preserve = keep_content && !card.content.trim().is_empty();
        if !preserve {
            card.title = title.trim().to_string();
            card.content = content.trim().to_string();
        }
        card.visible = true;
        card.font_color = effective_color;
        card.bg_mode = cfg_snapshot.answer_bg_mode.clone();
        card.updated_at = now_ms;
        card.clone()
    };

    if let Some(ans) = app.get_webview_window("answer") {
        // Position neatly below the floating pill on first show; preserve user's custom drag/resize afterwards.
        if !state.answer_positioned.swap(true, Ordering::AcqRel) {
            position_answer_below_pill(app, &ans);
        }
        if let Some(hwnd) = hwnd_of(&ans) {
            let _ = window::set_exclude_from_capture(hwnd, cfg_snapshot.exclude_overlay_from_capture);
            window::show_window_topmost_no_activate(hwnd);
        } else {
            let _ = ans.show();
        }
    }
    tracing::info!(
        keep_content = keep_content,
        font_color = %payload.font_color,
        bg_mode = %payload.bg_mode,
        content_chars = payload.content.chars().count(),
        "显示或更新屏幕回答框"
    );
    let _ = app.emit_to("answer", "answer-card", &payload);
    match persist_err {
        Some(e) => Err(e),
        None => Ok(()),
    }
}

fn monitor_containing_point(x: i32, y: i32) -> Option<MonitorInfo> {
    let monitors = capture::list_monitors();
    monitors
        .iter()
        .find(|m| x >= m.x && x < m.x + m.width && y >= m.y && y < m.y + m.height)
        .cloned()
        .or_else(|| capture::resolve_monitor("primary").ok())
}

fn position_answer_below_pill(app: &AppHandle, ans: &tauri::WebviewWindow) {
    let ans_size = ans
        .outer_size()
        .unwrap_or(PhysicalSize::new(440, 220));
    let ans_w = ans_size.width as i32;
    let ans_h = ans_size.height as i32;

    let (mut x, mut y, monitor) = if let Some(pill) = app.get_webview_window("pill") {
        if let (Ok(pos), Ok(size)) = (pill.outer_position(), pill.outer_size()) {
            let cx = pos.x + (size.width as i32) / 2;
            let cy = pos.y + (size.height as i32) / 2;
            let m = monitor_containing_point(cx, cy);
            (cx - ans_w / 2, pos.y + (size.height as i32) + 10, m)
        } else {
            let m = capture::resolve_monitor("primary").ok();
            let (dx, dy) = m
                .as_ref()
                .map(|m| (m.x + (m.width - ans_w) / 2, m.y + 96))
                .unwrap_or((200, 96));
            (dx, dy, m)
        }
    } else {
        let m = capture::resolve_monitor("primary").ok();
        let (dx, dy) = m
            .as_ref()
            .map(|m| (m.x + (m.width - ans_w) / 2, m.y + 96))
            .unwrap_or((200, 96));
        (dx, dy, m)
    };

    if let Some(work) = capture::work_area_containing_point(x + ans_w / 2, y + ans_h / 2)
        .or_else(|| monitor.map(|m| m.as_rect()))
    {
        let min_x = work.x + 12;
        let max_x = (work.x + work.width - ans_w - 12).max(min_x);
        let min_y = work.y + 12;
        let max_y = (work.y + work.height - ans_h - 12).max(min_y);
        x = x.clamp(min_x, max_x);
        y = y.clamp(min_y, max_y);
    }
    let _ = ans.set_position(PhysicalPosition::new(x, y));
}

#[cfg(windows)]
fn hwnd_of(win: &tauri::WebviewWindow) -> Option<isize> {
    win.hwnd().ok().map(|h| h.0 as isize)
}

#[cfg(not(windows))]
fn hwnd_of(_win: &tauri::WebviewWindow) -> Option<isize> {
    None
}

fn sync_hook_arming(state: &AppState, rt: &RuntimeState) {
    let armed_stop = rt.active || rt.pending_prompt.is_some();
    let armed_takeover = rt.active
        && rt.pause_reason.is_none()
        && !rt.privacy_shield
        && rt.pending_prompt.is_none();
    state.hooks.armed_for_stop.store(armed_stop, Ordering::Release);
    state
        .hooks
        .armed_for_takeover
        .store(armed_takeover, Ordering::Release);
}

fn broadcast_runtime_state(app: &AppHandle, state: &AppState, rt: &RuntimeState) {
    // P0-04: reject stale out-of-order snapshots so a delayed thread can never overwrite
    // a newer revision's hook arming or UI state.
    let mut prev = state.last_broadcast_revision.load(Ordering::Acquire);
    loop {
        if rt.revision < prev {
            tracing::debug!(
                snapshot_rev = rt.revision,
                last_rev = prev,
                "丢弃过期 RuntimeState 广播，保护最新 Hook 与 UI 状态"
            );
            return;
        }
        match state.last_broadcast_revision.compare_exchange(
            prev,
            rt.revision,
            Ordering::AcqRel,
            Ordering::Acquire,
        ) {
            Ok(_) => break,
            Err(actual) => prev = actual,
        }
    }
    sync_hook_arming(state, rt);
    if let Ok(guard) = state.privacy_tray_item.lock() {
        if let Some(item) = guard.as_ref() {
            let _ = item.set_checked(rt.privacy_shield);
        }
    }
    let _ = app.emit("runtime-state", rt);
}

fn apply_window_capture_exclusion(app: &AppHandle, exclude: bool) {
    for label in ["pill", "overlay", "answer"] {
        if let Some(win) = app.get_webview_window(label) {
            if let Some(hwnd) = hwnd_of(&win) {
                if let Err(e) = window::set_exclude_from_capture(hwnd, exclude) {
                    tracing::warn!("设置窗口 {label} 截屏排除失败: {e}");
                }
            }
        }
    }
}

fn align_overlay_to_monitor(app: &AppHandle, selector: &str) -> Result<MonitorInfo, String> {
    let monitor = capture::resolve_monitor(selector)?;
    if let Some(overlay) = app.get_webview_window("overlay") {
        let _ = overlay.set_position(PhysicalPosition::new(monitor.x, monitor.y));
        let _ = overlay.set_size(PhysicalSize::new(
            monitor.width.max(1) as u32,
            monitor.height.max(1) as u32,
        ));
    }
    Ok(monitor)
}

fn position_pill_top_center(app: &AppHandle) {
    let Ok(primary) = capture::resolve_monitor("primary") else {
        return;
    };
    if let Some(pill) = app.get_webview_window("pill") {
        let pill_w = pill
            .outer_size()
            .map(|s| s.width as i32)
            .unwrap_or(460);
        let x = primary.x + ((primary.width - pill_w) / 2).max(0);
        let y = primary.y + 24;
        let _ = pill.set_position(PhysicalPosition::new(x, y));
    }
}

fn show_pill_internal(app: &AppHandle, state: &AppState, focus_input: bool) {
    if let Some(pill) = app.get_webview_window("pill") {
        let _ = pill.show();
        if let Some(hwnd) = hwnd_of(&pill) {
            window::raise_pill_topmost(hwnd);
        }
        if focus_input {
            let _ = pill.set_focus();
        }
    }
    let rt = state.agent.set_command_bar_open(true);
    broadcast_runtime_state(app, state, &rt);
    if focus_input {
        let _ = app.emit_to("pill", "focus-command-input", true);
    }
}

fn hide_pill_internal(app: &AppHandle, state: &AppState) {
    if let Some(pill) = app.get_webview_window("pill") {
        let _ = pill.hide();
    }
    let rt = state.agent.set_command_bar_open(false);
    broadcast_runtime_state(app, state, &rt);
}

fn show_overlay_internal(
    app: &AppHandle,
    state: &AppState,
    cfg: &AppConfig,
    directive: &OverlayDirective,
) -> Result<(MonitorInfo, u64), String> {
    let _guard = state.overlay_lock.lock().unwrap();
    let monitor = align_overlay_to_monitor(app, &cfg.capture_monitor)?;
    let gen = state.overlay_generation.fetch_add(1, Ordering::AcqRel) + 1;
    if let Some(overlay) = app.get_webview_window("overlay") {
        if let Err(e) = overlay.set_ignore_cursor_events(true) {
            tracing::error!("设置覆盖层 ignore_cursor_events 失败，拒绝显示以防遮挡点击: {e}");
            return Err(format!("覆盖层穿透设置失败: {e}"));
        }
        if let Some(hwnd) = hwnd_of(&overlay) {
            if let Err(e) = window::set_overlay_click_through(hwnd) {
                tracing::error!("设置覆盖层 Win32 穿透样式失败，拒绝显示以防拦截输入: {e}");
                return Err(e);
            }
            let _ = window::set_exclude_from_capture(hwnd, cfg.exclude_overlay_from_capture);
            window::show_window_topmost_no_activate(hwnd);
        } else {
            let _ = overlay.show();
        }
    }
    let _ = app.emit_to("overlay", "overlay-directive", directive);
    let _ = app.emit_to("pill", "overlay-directive", directive);

    // Ensure Pill stays strictly above Overlay in z-order whenever Pill is open.
    if state.agent.snapshot().command_bar_open {
        if let Some(pill) = app.get_webview_window("pill") {
            if let Some(hwnd) = hwnd_of(&pill) {
                window::raise_pill_topmost(hwnd);
            }
        }
    }
    Ok((monitor, gen))
}

fn hide_overlay_locked(app: &AppHandle, state: &AppState, cfg: &AppConfig) {
    state.overlay_generation.fetch_add(1, Ordering::AcqRel);
    let directive = OverlayDirective::inactive_from_config(cfg);
    let _ = app.emit_to("overlay", "overlay-directive", &directive);
    let _ = app.emit_to("pill", "overlay-directive", &directive);
    if let Some(overlay) = app.get_webview_window("overlay") {
        let _ = overlay.hide();
    }
}

fn hide_overlay_internal(app: &AppHandle, state: &AppState, cfg: &AppConfig) {
    let _guard = state.overlay_lock.lock().unwrap();
    hide_overlay_locked(app, state, cfg);
}

fn hide_overlay_if_generation(app: &AppHandle, state: &AppState, cfg: &AppConfig, expected_gen: u64) {
    let _guard = state.overlay_lock.lock().unwrap();
    if state.overlay_generation.load(Ordering::Acquire) == expected_gen {
        hide_overlay_locked(app, state, cfg);
    }
}

// =========================
// IPC Commands: Config & Providers
// =========================

#[tauri::command]
pub fn get_config(state: State<'_, AppState>) -> AppConfig {
    state.config.lock().unwrap().clone()
}

#[tauri::command]
pub fn save_config(
    app: AppHandle,
    state: State<'_, AppState>,
    mut new_config: AppConfig,
) -> Result<(), String> {
    config::normalize_ui_fields(&mut new_config);
    config::save_config(&new_config)?;
    state
        .hooks
        .double_esc_enabled
        .store(new_config.double_esc_emergency_stop, Ordering::Relaxed);
    state
        .hooks
        .physical_mouse_override
        .store(new_config.physical_mouse_override, Ordering::Relaxed);

    apply_window_capture_exclusion(&app, new_config.exclude_overlay_from_capture);
    let _ = align_overlay_to_monitor(&app, &new_config.capture_monitor);

    // Sync live Answer Card font color / background mode immediately if open
    let now_ms = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0);
    let updated_card = {
        let mut card = state.answer_card.lock().unwrap();
        card.font_color = new_config.answer_font_color.clone();
        card.bg_mode = new_config.answer_bg_mode.clone();
        card.updated_at = now_ms;
        card.clone()
    };
    *state.config.lock().unwrap() = new_config.clone();
    let _ = app.emit("config-updated", &new_config);
    if updated_card.visible {
        let _ = app.emit_to("answer", "answer-card", &updated_card);
    }
    Ok(())
}

/// Lightweight field-level toggle for `auto_learning` (P1-09): updates ONLY `auto_learning`
/// on the saved config without committing unrelated unsaved drafts from other settings tabs.
#[tauri::command]
pub fn set_auto_learning(state: State<'_, AppState>, enabled: bool) -> Result<(), String> {
    let mut cfg = state.config.lock().unwrap();
    let mut next = cfg.clone();
    next.auto_learning = enabled;
    config::save_config(&next)?;
    *cfg = next;
    Ok(())
}

#[tauri::command]
pub async fn test_provider_connection(
    state: State<'_, AppState>,
    provider_id: String,
) -> Result<ConnectionTestResult, String> {
    let profile = {
        let cfg = state.config.lock().unwrap();
        cfg.providers
            .iter()
            .find(|p| p.id == provider_id)
            .cloned()
            .ok_or_else(|| format!("未找到服务商: {provider_id}"))?
    };

    let result = model::test_provider_connection(&profile).await;
    if result.ok && !result.models.is_empty() {
        let updated_cfg = {
            let mut cfg = state.config.lock().unwrap();
            if let Some(p) = cfg.providers.iter_mut().find(|p| p.id == provider_id) {
                p.cached_models = result.models.clone();
            }
            cfg.clone()
        };
        let _ = config::save_config(&updated_cfg);
    }
    Ok(result)
}

// =========================
// IPC Commands: Runtime & Window Control
// =========================

#[tauri::command]
pub fn get_runtime_state(state: State<'_, AppState>) -> RuntimeState {
    state.agent.snapshot()
}

#[tauri::command]
pub fn show_command_bar(app: AppHandle, state: State<'_, AppState>) {
    show_pill_internal(&app, &state, true);
}

#[tauri::command]
pub fn hide_command_bar(app: AppHandle, state: State<'_, AppState>) {
    hide_pill_internal(&app, &state);
}

#[tauri::command]
pub fn start_pill_drag(app: AppHandle) -> Result<(), String> {
    let pill = app
        .get_webview_window("pill")
        .ok_or_else(|| "悬浮条窗口未就绪".to_string())?;
    let hwnd = hwnd_of(&pill).ok_or_else(|| "无法获取悬浮条窗口句柄".to_string())?;
    window::start_native_drag(hwnd)
}

/// Dynamically shrinks/expands the transparent Pill window in both width and height to fit
/// its exact visible content while preserving horizontal center anchor (clamped inside monitor bounds)
/// so transparent regions never swallow desktop mouse clicks.
#[tauri::command]
pub fn set_pill_bounds(app: AppHandle, width: u32, height: u32) -> Result<(), String> {
    let clamped_w = width.clamp(config::PILL_MIN_WIDTH, config::PILL_HARD_MAX_WIDTH + 20);
    let clamped_h = height.clamp(54, 340);
    if let Some(pill) = app.get_webview_window("pill") {
        let scale = pill.scale_factor().unwrap_or(1.0);
        let old_pos = pill.outer_position().ok();
        let old_size = pill.outer_size().ok();
        let new_phys_w = (clamped_w as f64 * scale).round() as i32;
        let new_phys_h = (clamped_h as f64 * scale).round() as i32;

        if let Some(sz) = old_size {
            if (sz.width as i32 - new_phys_w).abs() <= 1
                && (sz.height as i32 - new_phys_h).abs() <= 1
            {
                return Ok(());
            }
        }

        pill.set_size(LogicalSize::new(clamped_w as f64, clamped_h as f64))
            .map_err(|e| format!("调整悬浮条尺寸失败: {e}"))?;

        if let (Some(pos), Some(sz)) = (old_pos, old_size) {
            let width_changed = (sz.width as i32 - new_phys_w).abs() > 1;
            let height_changed = (sz.height as i32 - new_phys_h).abs() > 1;
            if width_changed || height_changed {
                let center_x = pos.x + (sz.width as i32) / 2;
                let center_y = pos.y + (sz.height as i32) / 2;
                let mut new_x = if width_changed {
                    center_x - new_phys_w / 2
                } else {
                    pos.x
                };
                let mut new_y = pos.y;
                // P2-02: clamp BOTH X and Y against the true Windows `rcWork` work area of the
                // containing monitor (respecting bottom, top, side, and multi-row taskbars at any DPI)
                // so expanding to 4 lines or a prompt card shifts into view instead of clipping off-screen.
                if let Some(work) = capture::work_area_containing_point(center_x, center_y)
                    .or_else(|| monitor_containing_point(center_x, center_y).map(|m| m.as_rect()))
                {
                    let margin = (8.0 * scale).round() as i32;
                    let min_x = work.x + margin;
                    let max_x = (work.x + work.width - new_phys_w - margin).max(min_x);
                    let min_y = work.y + margin;
                    let max_y = (work.y + work.height - new_phys_h - margin).max(min_y);
                    new_x = new_x.clamp(min_x, max_x);
                    new_y = new_y.clamp(min_y, max_y);
                }
                if new_x != pos.x || new_y != pos.y {
                    let _ = pill.set_position(PhysicalPosition::new(new_x, new_y));
                }
            }
        }
    }
    Ok(())
}

/// Legacy single-axis height helper (kept for compatibility; preserves current pill width).
#[tauri::command]
pub fn set_pill_height(app: AppHandle, height: u32) -> Result<(), String> {
    let cur_w = app
        .get_webview_window("pill")
        .and_then(|p| {
            let scale = p.scale_factor().ok()?;
            let sz = p.outer_size().ok()?;
            Some((sz.width as f64 / scale).round() as u32)
        })
        .unwrap_or(config::PILL_MIN_WIDTH);
    set_pill_bounds(app, cur_w, height)
}

#[tauri::command]
pub fn get_answer_card(state: State<'_, AppState>) -> AnswerCardPayload {
    state.answer_card.lock().unwrap().clone()
}

#[tauri::command]
pub fn hide_answer_card(app: AppHandle, state: State<'_, AppState>) {
    let payload = {
        let mut card = state.answer_card.lock().unwrap();
        card.visible = false;
        card.clone()
    };
    if let Some(ans) = app.get_webview_window("answer") {
        if let Some(hwnd) = hwnd_of(&ans) {
            window::hide_window_native(hwnd);
        }
        let _ = ans.hide();
    }
    tracing::info!("已关闭屏幕回答框");
    let _ = app.emit_to("answer", "answer-card", &payload);
}

#[tauri::command]
pub fn set_answer_bg_mode(
    app: AppHandle,
    state: State<'_, AppState>,
    mode: String,
) -> Result<AnswerCardPayload, String> {
    let normalized = config::normalize_answer_bg_mode(&mode);
    let updated_cfg = {
        let mut cfg = state.config.lock().unwrap();
        let mut next = cfg.clone();
        next.answer_bg_mode = normalized.clone();
        config::save_config(&next)?;
        *cfg = next.clone();
        next
    };
    let payload = {
        let mut card = state.answer_card.lock().unwrap();
        card.bg_mode = normalized;
        card.clone()
    };
    let _ = app.emit("config-updated", &updated_cfg);
    let _ = app.emit_to("answer", "answer-card", &payload);
    Ok(payload)
}

#[tauri::command]
pub fn start_answer_drag(app: AppHandle) -> Result<(), String> {
    let ans = app
        .get_webview_window("answer")
        .ok_or_else(|| "回答框窗口未就绪".to_string())?;
    let hwnd = hwnd_of(&ans).ok_or_else(|| "无法获取回答框窗口句柄".to_string())?;
    window::start_native_drag(hwnd)
}

#[tauri::command]
pub fn start_answer_resize(app: AppHandle, direction: String) -> Result<(), String> {
    let ans = app
        .get_webview_window("answer")
        .ok_or_else(|| "回答框窗口未就绪".to_string())?;
    let hwnd = hwnd_of(&ans).ok_or_else(|| "无法获取回答框窗口句柄".to_string())?;
    window::start_native_resize(hwnd, &direction)
}

#[tauri::command]
pub fn notify_theme_changed(app: AppHandle, dark: bool) {
    let theme = if dark { "dark" } else { "light" };
    let _ = app.emit_to("answer", "theme-changed", theme);
    let _ = app.emit_to("pill", "theme-changed", theme);
}

/// Atomically performs `submit_or_steer` plus channel registration or `Steer` delivery under a
/// single `active_runner_tx` lock (P1-01) so a fast-path Runner settling its task under the same
/// lock can NEVER race with and drop an accepted `Steer`.
fn submit_or_steer_atomic(
    agent: &AgentController,
    runner_slot: &Mutex<Option<(u64, mpsc::UnboundedSender<RunnerCommand>)>>,
    trimmed: String,
    cfg: &AppConfig,
) -> Result<(RuntimeState, Option<(u64, mpsc::UnboundedReceiver<RunnerCommand>)>), String> {
    let mut slot = runner_slot.lock().unwrap();
    let (rt, is_new) = agent.submit_or_steer(trimmed.clone(), cfg)?;
    let new_runner = if is_new {
        if let Some(tid) = rt.task_id {
            let (cmd_tx, cmd_rx) = mpsc::unbounded_channel::<RunnerCommand>();
            if let Some((_, old_tx)) = slot.take() {
                let _ = old_tx.send(RunnerCommand::Stop);
            }
            *slot = Some((tid, cmd_tx));
            Some((tid, cmd_rx))
        } else {
            None
        }
    } else {
        // Send Steer directly via the held lock (never call `send_runner_cmd` which would re-lock).
        if let Some((_, tx)) = slot.as_ref() {
            let _ = tx.send(RunnerCommand::Steer(trimmed));
        }
        None
    };
    Ok((rt, new_runner))
}

#[tauri::command]
pub fn submit_task(
    app: AppHandle,
    state: State<'_, AppState>,
    task: String,
) -> Result<RuntimeState, String> {
    let cfg = state.config.lock().unwrap().clone();
    let trimmed = task.trim().to_string();
    let (rt, new_runner) =
        submit_or_steer_atomic(&state.agent, &state.active_runner_tx, trimmed.clone(), &cfg)?;
    state.hooks.reset_mouse_anchor();
    broadcast_runtime_state(&app, &state, &rt);

    if let Some((tid, cmd_rx)) = new_runner {
        let app_clone = app.clone();
        tauri::async_runtime::spawn(async move {
            runner::run_task(app_clone, tid, trimmed, cfg, cmd_rx).await;
        });
    }

    Ok(rt)
}

#[tauri::command]
pub fn set_user_typing_pause(
    app: AppHandle,
    state: State<'_, AppState>,
    task_id: u64,
    paused: bool,
) {
    if let Some(rt) = state.agent.bump_revision_on_typing(task_id, paused) {
        if paused {
            send_runner_cmd(&state, RunnerCommand::Interrupt);
        } else {
            send_runner_cmd(&state, RunnerCommand::Resume);
        }
        broadcast_runtime_state(&app, &state, &rt);
    }
}

#[tauri::command]
pub fn resume_task(
    app: AppHandle,
    state: State<'_, AppState>,
    task_id: Option<u64>,
) -> Result<RuntimeState, String> {
    let rt = state.agent.resume_task(task_id)?;
    state.hooks.reset_mouse_anchor();
    send_runner_cmd(&state, RunnerCommand::Resume);
    broadcast_runtime_state(&app, &state, &rt);
    Ok(rt)
}

#[tauri::command]
pub fn emergency_stop(app: AppHandle, state: State<'_, AppState>, reason: String) -> RuntimeState {
    send_runner_cmd(&state, RunnerCommand::Stop);
    let rt = state.agent.emergency_stop(&reason);
    let cfg = state.config.lock().unwrap().clone();
    hide_overlay_internal(&app, &state, &cfg);
    broadcast_runtime_state(&app, &state, &rt);
    rt
}

#[tauri::command]
pub fn window_escape_stop(app: AppHandle, state: State<'_, AppState>, generation: u64) {
    if let Some(rt) = state.agent.window_escape_stop(generation) {
        send_runner_cmd(&state, RunnerCommand::Stop);
        state.hooks.record_esc_handled();
        let cfg = state.config.lock().unwrap().clone();
        hide_overlay_internal(&app, &state, &cfg);
        broadcast_runtime_state(&app, &state, &rt);
    }
}

#[tauri::command]
pub fn set_privacy_shield(
    app: AppHandle,
    state: State<'_, AppState>,
    enabled: bool,
) -> RuntimeState {
    let rt = state.agent.set_privacy_shield(enabled);
    if enabled {
        send_runner_cmd(&state, RunnerCommand::Interrupt);
        let cfg = state.config.lock().unwrap().clone();
        hide_overlay_internal(&app, &state, &cfg);
    }
    broadcast_runtime_state(&app, &state, &rt);
    rt
}

#[tauri::command]
pub fn resolve_prompt(
    app: AppHandle,
    state: State<'_, AppState>,
    id: String,
    choice: String,
) -> Result<RuntimeState, String> {
    let rt = state.agent.resolve_prompt(&id, &choice)?;
    send_runner_cmd(
        &state,
        RunnerCommand::PromptResolved {
            id,
            choice,
            resolved_revision: rt.revision,
        },
    );
    let cfg = state.config.lock().unwrap().clone();
    if !rt.active {
        hide_overlay_internal(&app, &state, &cfg);
    }
    broadcast_runtime_state(&app, &state, &rt);
    Ok(rt)
}

// =========================
// IPC Commands: Platform Self-Test & Diagnostics
// =========================

#[tauri::command]
pub fn list_monitors() -> Vec<MonitorInfo> {
    capture::list_monitors()
}

#[tauri::command]
pub async fn test_capture_screen(state: State<'_, AppState>) -> Result<CaptureResult, String> {
    let (selector, max_w) = {
        let cfg = state.config.lock().unwrap();
        (cfg.capture_monitor.clone(), cfg.capture_max_width)
    };
    tokio::task::spawn_blocking(move || capture::capture_screen_jpeg(&selector, max_w, 82))
        .await
        .map_err(|e| format!("截屏任务异常: {e}"))?
}

#[tauri::command]
pub async fn test_send_input(
    app: AppHandle,
    state: State<'_, AppState>,
    action: String,
) -> Result<String, String> {
    let cfg = state.config.lock().unwrap().clone();
    let directive = OverlayDirective {
        active: true,
        cursor_x: None,
        cursor_y: None,
        cursor_trail: None,
        click_ripple: false,
        highlight_box: None,
        subtitle: Some("本地自检：正在平滑移动光标（附带 AI 注入标记）".to_string()),
        cursor_color: cfg.cursor_color.clone(),
        show_edge_glow: cfg.show_edge_glow,
        show_subtitles: cfg.show_subtitles,
        subtitle_position: cfg.subtitle_position.clone(),
        opacity: cfg.overlay_opacity,
    };
    let (monitor, overlay_gen) = show_overlay_internal(&app, &state, &cfg, &directive)?;
    let (tx, ty) = input::normalized_to_physical(&monitor, 500.0, 500.0);

    // Exercise deterministic pill avoidance if pill covers center target
    let pill_avoided = app
        .get_webview_window("pill")
        .and_then(|p| hwnd_of(&p))
        .map(|hwnd| window::avoid_pill_if_needed(hwnd, tx, ty, &monitor.as_rect()))
        .unwrap_or(false);

    let rev_before = state.agent.current_revision();
    let agent = state.agent.clone();
    let monitor_clone = monitor.clone();
    let plan = input::plan_mouse_move(&monitor_clone, tx, ty, Some(240));

    let _ = app.emit_to(
        "overlay",
        "overlay-pointer-start",
        PointerTrailPayload {
            trail: plan.trail.clone(),
            click_ripple: action == "click",
        },
    );

    tokio::task::spawn_blocking(move || input::run_mouse_move_plan(&plan, || {
        agent.current_revision() != rev_before
    }))
    .await
    .map_err(|e| format!("输入注入线程异常: {e}"))??;

    // Brief yield so the dedicated low-level hook thread processes the last WM_MOUSEMOVE.
    tokio::time::sleep(Duration::from_millis(30)).await;

    let app_for_hide = app.clone();
    let cfg_for_hide = cfg.clone();
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(950)).await;
        let st = app_for_hide.state::<AppState>();
        hide_overlay_if_generation(&app_for_hide, &st, &cfg_for_hide, overlay_gen);
    });

    let hook_snap = state.hooks.snapshot();
    Ok(format!(
        "光标已平滑移动至显示器 {} 中心 ({tx}, {ty}) · 钩子核对 AI 移动 {} 次{}",
        monitor.index + 1,
        hook_snap.move_receipts,
        if pill_avoided { " · 已自动避让悬浮条" } else { "" }
    ))
}

#[tauri::command]
pub fn get_hook_status(state: State<'_, AppState>) -> HookStatusSnapshot {
    state.hooks.snapshot()
}

#[tauri::command]
pub async fn demo_overlay(app: AppHandle, state: State<'_, AppState>) -> Result<(), String> {
    let cfg = state.config.lock().unwrap().clone();
    let monitor = capture::resolve_monitor(&cfg.capture_monitor)?;
    let w = monitor.width as f64;
    let h = monitor.height as f64;
    let trail = CursorTrail {
        id: 900_001,
        from_x: w * 0.25,
        from_y: h * 0.62,
        ctrl_x: w * 0.42,
        ctrl_y: h * 0.26,
        to_x: w * 0.56,
        to_y: h * 0.45,
        duration_ms: 480,
    };

    let directive = OverlayDirective {
        active: true,
        cursor_x: Some(trail.to_x),
        cursor_y: Some(trail.to_y),
        cursor_trail: None,
        click_ripple: true,
        highlight_box: Some(HighlightBox {
            x: trail.to_x - 84.0,
            y: trail.to_y - 26.0,
            width: 168.0,
            height: 52.0,
            label: "目标按钮预览".to_string(),
        }),
        subtitle: Some("透明覆盖层预览：平滑轨迹、目标高亮与边缘光效".to_string()),
        cursor_color: cfg.cursor_color.clone(),
        show_edge_glow: cfg.show_edge_glow,
        show_subtitles: cfg.show_subtitles,
        subtitle_position: cfg.subtitle_position.clone(),
        opacity: cfg.overlay_opacity,
    };
    let (_m, overlay_gen) = show_overlay_internal(&app, &state, &cfg, &directive)?;
    let _ = app.emit_to(
        "overlay",
        "overlay-pointer-start",
        PointerTrailPayload {
            trail,
            click_ripple: true,
        },
    );

    let app_hide = app.clone();
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(2200)).await;
        let st = app_hide.state::<AppState>();
        hide_overlay_if_generation(&app_hide, &st, &cfg, overlay_gen);
    });
    Ok(())
}

#[tauri::command]
pub fn trigger_demo_prompt(app: AppHandle, state: State<'_, AppState>) -> RuntimeState {
    let rt = state.agent.trigger_demo_prompt();
    let cfg = state.config.lock().unwrap().clone();

    // 1. Show click-through non-activating Overlay FIRST
    if let Ok(monitor) = capture::resolve_monitor(&cfg.capture_monitor) {
        let directive = OverlayDirective {
            active: true,
            cursor_x: None,
            cursor_y: None,
            cursor_trail: None,
            click_ripple: false,
            highlight_box: Some(HighlightBox {
                x: monitor.width as f64 * 0.5 - 90.0,
                y: monitor.height as f64 * 0.5 - 24.0,
                width: 180.0,
                height: 48.0,
                label: "高危操作确认目标（预览）".to_string(),
            }),
            subtitle: Some("高危操作已拦截，等待确认（可双击 Esc 测试急停）".to_string()),
            cursor_color: "#e11d48".to_string(),
            show_edge_glow: cfg.show_edge_glow,
            show_subtitles: cfg.show_subtitles,
            subtitle_position: cfg.subtitle_position.clone(),
            opacity: cfg.overlay_opacity,
        };
        let _ = show_overlay_internal(&app, &state, &cfg, &directive);
    }

    // 2. Show & raise Pill strictly ABOVE Overlay so confirmation buttons are always clickable
    show_pill_internal(&app, &state, false);
    broadcast_runtime_state(&app, &state, &rt);

    rt
}

#[tauri::command]
pub fn restart_as_admin(app: AppHandle, state: State<'_, AppState>) -> Result<(), String> {
    if privilege::is_process_elevated() {
        return Ok(());
    }
    privilege::restart_as_admin()?;
    state.hooks.shutdown();
    app.exit(0);
    Ok(())
}

// =========================
// IPC Commands: Usage & Memory
// =========================

#[tauri::command]
pub fn get_usage_stats() -> UsageStatsSnapshot {
    telemetry::load_usage_stats()
}

#[tauri::command]
pub fn reset_usage_stats(app: AppHandle) -> Result<UsageStatsSnapshot, String> {
    let fresh = telemetry::reset_usage_stats()?;
    let _ = app.emit("usage-updated", &fresh);
    Ok(fresh)
}

#[tauri::command]
pub fn list_playbooks() -> Result<PlaybookMap, String> {
    memory::load_playbooks()
}

#[tauri::command]
pub fn update_playbook(
    key: String,
    replacement: Option<PlaybookEntry>,
) -> Result<PlaybookMap, String> {
    memory::update_playbook(key, replacement)
}

#[tauri::command]
pub fn reset_playbook_health(key: String) -> Result<PlaybookMap, String> {
    memory::reset_playbook_health(&key)
}

#[tauri::command]
pub fn list_workflows() -> Result<Vec<WorkflowEntry>, String> {
    memory::load_workflows()
}

#[tauri::command]
pub fn save_workflow(workflow: WorkflowEntry) -> Result<Vec<WorkflowEntry>, String> {
    memory::upsert_workflow(workflow)
}

#[tauri::command]
pub fn delete_workflow(id: String) -> Result<Vec<WorkflowEntry>, String> {
    memory::delete_workflow(&id)
}

#[tauri::command]
pub fn list_preferences() -> Result<Vec<UserPreference>, String> {
    memory::load_preferences()
}

#[tauri::command]
pub fn save_preference(
    id: Option<String>,
    content: String,
) -> Result<Vec<UserPreference>, String> {
    memory::save_preference(id, content)
}

#[tauri::command]
pub fn delete_preference(id: String) -> Result<Vec<UserPreference>, String> {
    memory::delete_preference(&id)
}

#[tauri::command]
pub fn save_experience_item(
    app_key: String,
    exp_id: Option<String>,
    content: String,
    precondition: Option<String>,
) -> Result<PlaybookMap, String> {
    memory::save_experience_item(&app_key, exp_id.as_deref(), content, precondition)
}

#[tauri::command]
pub fn delete_experience_item(app_key: String, exp_id: String) -> Result<PlaybookMap, String> {
    memory::delete_experience_item(&app_key, &exp_id)
}

#[tauri::command]
pub fn restore_experience_version(app_key: String, exp_id: String) -> Result<PlaybookMap, String> {
    memory::restore_experience_version(&app_key, &exp_id)
}

#[tauri::command]
pub fn get_memory_overview() -> Result<MemoryOverview, String> {
    memory::get_memory_overview()
}

#[tauri::command]
pub async fn trigger_memory_organize(app: AppHandle) -> Result<OrganizeResult, String> {
    memory::dreaming::run_manual_organize(&app).await
}

#[tauri::command]
pub fn get_memory_organize_status() -> Option<memory::dreaming::OrganizeProgressEvent> {
    memory::dreaming::current_organize_progress()
}

#[tauri::command]
pub fn clear_all_memory() -> Result<(), String> {
    memory::clear_all_memory()
}

// =========================
// Application Bootstrap & Tray / Global Shortcut / Hook Bridge
// =========================

pub fn run() {
    // Persist tracing logs to %APPDATA%/LiteSkydive/logs/liteskydive.log in addition to stderr
    // so diagnostics remain available when started from an external terminal.
    let log_file: Option<std::sync::Arc<std::sync::Mutex<std::fs::File>>> = {
        let path = crate::storage::data_dir()
            .ok()
            .map(|d| d.join("logs").join("liteskydive.log"));
        path.and_then(|p| {
            let _ = std::fs::create_dir_all(p.parent()?);
            std::fs::OpenOptions::new()
                .create(true)
                .append(true)
                .open(&p)
                .ok()
                .map(|f| std::sync::Arc::new(std::sync::Mutex::new(f)))
        })
    };

    struct SharedLogWriter(std::sync::Arc<std::sync::Mutex<std::fs::File>>);
    impl std::io::Write for SharedLogWriter {
        fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
            if let Ok(mut f) = self.0.lock() {
                let n = f.write(buf)?;
                let _ = f.flush();
                Ok(n)
            } else {
                Ok(buf.len())
            }
        }
        fn flush(&mut self) -> std::io::Result<()> {
            if let Ok(mut f) = self.0.lock() {
                let _ = f.flush();
            }
            Ok(())
        }
    }
    #[derive(Clone)]
    struct SharedMakeWriter(std::sync::Arc<std::sync::Mutex<std::fs::File>>);
    impl<'a> tracing_subscriber::fmt::MakeWriter<'a> for SharedMakeWriter {
        type Writer = SharedLogWriter;
        fn make_writer(&'a self) -> Self::Writer {
            SharedLogWriter(self.0.clone())
        }
    }

    let filter = tracing_subscriber::EnvFilter::try_from_default_env()
        .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("info"));
    let registry = tracing_subscriber::registry();
    use tracing_subscriber::layer::SubscriberExt;
    use tracing_subscriber::util::SubscriberInitExt;
    use tracing_subscriber::Layer;
    match log_file {
        Some(f) => {
            let file_layer = tracing_subscriber::fmt::layer()
                .with_ansi(false)
                .with_writer(SharedMakeWriter(f));
            let stderr_layer = tracing_subscriber::fmt::layer().with_writer(std::io::stderr);
            registry
                .with(filter)
                .with(stderr_layer.and_then(file_layer))
                .init();
        }
        None => {
            registry
                .with(filter)
                .with(tracing_subscriber::fmt::layer().with_writer(std::io::stderr))
                .init();
        }
    }

    let cfg = config::load_config();
    let is_elevated = privilege::is_process_elevated();

    let (hook_tx, mut hook_rx) = mpsc::unbounded_channel::<HookEvent>();
    let hooks = hook::start_hooks(
        hook_tx,
        cfg.double_esc_emergency_stop,
        cfg.physical_mouse_override,
    );
    let restricted_input = hooks.is_restricted_input();
    let agent = Arc::new(AgentController::new(is_elevated, restricted_input));

    let wake_shortcut_str = cfg.wake_shortcut.clone();

    let app_state = AppState {
        config: Mutex::new(cfg.clone()),
        agent,
        hooks: hooks.clone(),
        overlay_generation: AtomicU64::new(0),
        overlay_lock: Mutex::new(()),
        last_broadcast_revision: AtomicU64::new(0),
        active_runner_tx: Mutex::new(None),
        privacy_tray_item: Mutex::new(None),
        answer_card: Mutex::new(AnswerCardPayload::from_config(&cfg)),
        answer_positioned: AtomicBool::new(false),
    };

    let shortcut_plugin = tauri_plugin_global_shortcut::Builder::new()
        .with_handler(|app, _shortcut, event| {
            if event.state == tauri_plugin_global_shortcut::ShortcutState::Pressed {
                let state = app.state::<AppState>();
                let open = state.agent.snapshot().command_bar_open;
                if open {
                    hide_pill_internal(app, &state);
                } else {
                    show_pill_internal(app, &state, true);
                }
            }
        })
        .build();

    tauri::Builder::default()
        .plugin(shortcut_plugin)
        .manage(app_state)
        .setup(move |app| {
            let handle = app.handle().clone();

            // 1. Configure Overlay click-through + capture exclusion + monitor bounds
            if let Some(overlay) = app.get_webview_window("overlay") {
                let _ = overlay.set_ignore_cursor_events(true);
                if let Some(hwnd) = hwnd_of(&overlay) {
                    let _ = window::set_overlay_click_through(hwnd);
                }
            }
            if let Some(pill) = app.get_webview_window("pill") {
                if let Some(hwnd) = hwnd_of(&pill) {
                    window::set_pill_tool_style(hwnd);
                }
            }
            if let Some(ans) = app.get_webview_window("answer") {
                if let Some(hwnd) = hwnd_of(&ans) {
                    window::set_pill_tool_style(hwnd);
                }
            }
            apply_window_capture_exclusion(&handle, cfg.exclude_overlay_from_capture);
            let _ = align_overlay_to_monitor(&handle, &cfg.capture_monitor);
            position_pill_top_center(&handle);

            // 2. Register global wake shortcut (default Alt+Space)
            {
                use tauri_plugin_global_shortcut::GlobalShortcutExt;
                let sc = if wake_shortcut_str.trim().is_empty() {
                    "Alt+Space"
                } else {
                    wake_shortcut_str.trim()
                };
                if let Err(e) = handle.global_shortcut().register(sc) {
                    tracing::warn!("注册全局快捷键 {} 失败（可能被其他程序占用）: {}", sc, e);
                }
            }

            // 3. Build System Tray
            let item_pill = MenuItem::with_id(app, "open_pill", "打开悬浮指令条 (Alt+Space)", true, None::<&str>)?;
            let item_settings = MenuItem::with_id(app, "open_settings", "打开设置面板", true, None::<&str>)?;
            let item_privacy = CheckMenuItem::with_id(app, "toggle_privacy", "一键隐私遮蔽", true, false, None::<&str>)?;
            let item_stop = MenuItem::with_id(app, "emergency_stop", "立即停止当前任务", true, None::<&str>)?;
            let sep = PredefinedMenuItem::separator(app)?;
            let item_quit = MenuItem::with_id(app, "quit", "退出 LiteSkydive", true, None::<&str>)?;

            {
                let state = app.state::<AppState>();
                *state.privacy_tray_item.lock().unwrap() = Some(item_privacy.clone());
            }

            let menu = Menu::with_items(
                app,
                &[&item_pill, &item_settings, &item_privacy, &item_stop, &sep, &item_quit],
            )?;

            let mut tray_builder = TrayIconBuilder::with_id("main-tray")
                .tooltip("LiteSkydive — 实时桌面操控智能体")
                .menu(&menu)
                .on_menu_event(|app, event| {
                    let state = app.state::<AppState>();
                    match event.id.as_ref() {
                        "open_pill" => show_pill_internal(app, &state, true),
                        "open_settings" => {
                            if let Some(main_win) = app.get_webview_window("main") {
                                let _ = main_win.show();
                                let _ = main_win.unminimize();
                                let _ = main_win.set_focus();
                            }
                        }
                        "toggle_privacy" => {
                            let next = !state.agent.snapshot().privacy_shield;
                            let rt = state.agent.set_privacy_shield(next);
                            if next {
                                send_runner_cmd(&state, RunnerCommand::Interrupt);
                                let cfg = state.config.lock().unwrap().clone();
                                hide_overlay_internal(app, &state, &cfg);
                            }
                            broadcast_runtime_state(app, &state, &rt);
                        }
                        "emergency_stop" => {
                            send_runner_cmd(&state, RunnerCommand::Stop);
                            let rt = state.agent.emergency_stop("托盘急停");
                            let cfg = state.config.lock().unwrap().clone();
                            hide_overlay_internal(app, &state, &cfg);
                            broadcast_runtime_state(app, &state, &rt);
                        }
                        "quit" => {
                            state.hooks.shutdown();
                            app.exit(0);
                        }
                        _ => {}
                    }
                })
                .on_tray_icon_event(|tray, event| {
                    if let TrayIconEvent::Click {
                        button: MouseButton::Left,
                        button_state: MouseButtonState::Up,
                        ..
                    } = event
                    {
                        let app = tray.app_handle();
                        let state = app.state::<AppState>();
                        show_pill_internal(app, &state, true);
                    }
                });

            if let Some(icon) = app.default_window_icon().cloned() {
                tray_builder = tray_builder.icon(icon);
            }
            let _tray = tray_builder.build(app)?;

            // 4. Spawn async hook event bridge (delivers < 100ms emergency stop & physical takeover)
            let hook_handle = handle.clone();
            tauri::async_runtime::spawn(async move {
                while let Some(ev) = hook_rx.recv().await {
                    let state = hook_handle.state::<AppState>();
                    match ev {
                        HookEvent::DoubleEscEmergencyStop { source } => {
                            send_runner_cmd(&state, RunnerCommand::Stop);
                            state.hooks.record_esc_handled();
                            let rt = state.agent.emergency_stop("双击 Esc 急停");
                            let cfg = state.config.lock().unwrap().clone();
                            hide_overlay_internal(&hook_handle, &state, &cfg);
                            broadcast_runtime_state(&hook_handle, &state, &rt);
                            let _ = hook_handle.emit(
                                "hook-signal",
                                hook::HookSignal {
                                    kind: "emergency_stop".to_string(),
                                    detail: format!("双击 Esc 急停已触发 (source={source})"),
                                },
                            );
                        }
                        HookEvent::HumanTakeover { detail } => {
                            if let Some(rt) = state.agent.handle_human_takeover(&detail) {
                                send_runner_cmd(&state, RunnerCommand::Interrupt);
                                show_pill_internal(&hook_handle, &state, false);
                                broadcast_runtime_state(&hook_handle, &state, &rt);
                                let _ = hook_handle.emit(
                                    "hook-signal",
                                    hook::HookSignal {
                                        kind: "takeover".to_string(),
                                        detail,
                                    },
                                );
                            }
                        }
                        HookEvent::HumanActivity => {}
                        HookEvent::Diagnostic(sig) => {
                            let _ = hook_handle.emit("hook-signal", sig);
                        }
                    }
                }
            });

            // 5. Spawn idle auto-resume watchdog enforcing all 5 safety invariants (DESIGN.md §5)
            let resume_handle = handle.clone();
            tauri::async_runtime::spawn(async move {
                let mut interval = tokio::time::interval(Duration::from_millis(200));
                loop {
                    interval.tick().await;
                    let state = resume_handle.state::<AppState>();
                    let takeover_idle_ms = state.config.lock().unwrap().takeover_idle_ms;
                    let idle_ms = state.hooks.ms_since_last_human_activity();
                    let any_held = hook::any_physical_key_held();
                    if let Some(rt) =
                        state
                            .agent
                            .try_idle_auto_resume(takeover_idle_ms, idle_ms, any_held)
                    {
                        state.hooks.reset_mouse_anchor();
                        send_runner_cmd(&state, RunnerCommand::Resume);
                        broadcast_runtime_state(&resume_handle, &state, &rt);
                        let _ = resume_handle.emit(
                            "hook-signal",
                            hook::HookSignal {
                                kind: "auto_resume".to_string(),
                                detail: format!("键鼠静止 {}ms 后自动继续任务", takeover_idle_ms),
                            },
                        );
                    }
                }
            });

            // 6. Spawn lightweight background Dreaming scheduler (5-min check, 0 CPU/API when clean)
            memory::dreaming::spawn_dreaming_scheduler(handle.clone());

            Ok(())
        })
        .on_window_event(|window, event| {
            if let WindowEvent::CloseRequested { api, .. } = event {
                // Never destroy any of the three managed windows (e.g. via Alt+F4);
                // hide cleanly so Pill & Overlay remain reusable for the entire app lifetime.
                api.prevent_close();
                let _ = window.hide();
                let app = window.app_handle();
                let state = app.state::<AppState>();
                match window.label() {
                    "pill" => {
                        let rt = if state.agent.snapshot().pending_prompt.is_some()
                            || state.agent.snapshot().active
                        {
                            send_runner_cmd(&state, RunnerCommand::Stop);
                            let stopped = state.agent.emergency_stop("关闭悬浮条");
                            let cfg = state.config.lock().unwrap().clone();
                            hide_overlay_internal(app, &state, &cfg);
                            stopped
                        } else {
                            state.agent.set_command_bar_open(false)
                        };
                        broadcast_runtime_state(app, &state, &rt);
                    }
                    "overlay" => {
                        let cfg = state.config.lock().unwrap().clone();
                        hide_overlay_internal(app, &state, &cfg);
                    }
                    "answer" => {
                        let mut card = state.answer_card.lock().unwrap();
                        card.visible = false;
                    }
                    _ => {}
                }
            }
        })
        .invoke_handler(tauri::generate_handler![
            get_config,
            save_config,
            set_auto_learning,
            test_provider_connection,
            get_runtime_state,
            show_command_bar,
            hide_command_bar,
            start_pill_drag,
            set_pill_height,
            set_pill_bounds,
            get_answer_card,
            hide_answer_card,
            set_answer_bg_mode,
            start_answer_drag,
            start_answer_resize,
            notify_theme_changed,
            submit_task,
            set_user_typing_pause,
            resume_task,
            emergency_stop,
            window_escape_stop,
            set_privacy_shield,
            resolve_prompt,
            list_monitors,
            test_capture_screen,
            test_send_input,
            get_hook_status,
            demo_overlay,
            trigger_demo_prompt,
            restart_as_admin,
            get_usage_stats,
            reset_usage_stats,
            list_playbooks,
            update_playbook,
            reset_playbook_health,
            save_experience_item,
            delete_experience_item,
            restore_experience_version,
            list_preferences,
            save_preference,
            delete_preference,
            get_memory_overview,
            trigger_memory_organize,
            get_memory_organize_status,
            list_workflows,
            save_workflow,
            delete_workflow,
            clear_all_memory,
        ])
        .run(tauri::generate_context!())
        .expect("error while running LiteSkydive");
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Barrier;

    #[test]
    fn concurrent_submit_and_fast_settle_never_drop_steer_or_task() {
        // P1-01 concurrency proof: racing `submit_or_steer_atomic` against fast-path settlement
        // under the shared `active_runner_tx` mutex must ALWAYS either deliver `Steer` to the
        // existing runner OR spawn a fresh runner task — zero dropped submissions across 50 races.
        let mut cfg = AppConfig::default();
        if let Some(p) = cfg
            .providers
            .iter_mut()
            .find(|p| p.id == cfg.controller_provider)
        {
            p.api_key = "sk-test-dummy".to_string();
        }

        for _ in 0..50 {
            let agent = Arc::new(AgentController::new(false, false));
            let slot: Arc<Mutex<Option<(u64, mpsc::UnboundedSender<RunnerCommand>)>>> =
                Arc::new(Mutex::new(None));

            let (rt1, runner1) = submit_or_steer_atomic(
                &agent,
                &slot,
                "把字体改成白色".to_string(),
                &cfg,
            )
            .unwrap();
            let (tid1, mut rx1) = runner1.expect("first submit must spawn runner 1");
            assert_eq!(rt1.task_id, Some(tid1));

            let barrier = Arc::new(Barrier::new(2));
            let a_agent = agent.clone();
            let a_slot = slot.clone();
            let a_bar = barrier.clone();
            let runner_thread = std::thread::spawn(move || -> bool {
                a_bar.wait();
                let mut guard = a_slot.lock().unwrap();
                let mut got_steer = false;
                while let Ok(cmd) = rx1.try_recv() {
                    if let RunnerCommand::Steer(ref text) = cmd {
                        if text == "打开计算器" {
                            got_steer = true;
                        }
                    }
                }
                if !got_steer {
                    if a_agent.is_active_task(tid1) {
                        let _ = a_agent.finish_task(tid1, "completed", "done");
                    }
                    if let Some((tid, _)) = guard.as_ref() {
                        if *tid == tid1 {
                            *guard = None;
                        }
                    }
                }
                got_steer
            });

            let b_agent = agent.clone();
            let b_slot = slot.clone();
            let b_cfg = cfg.clone();
            let b_bar = barrier.clone();
            let submit_thread = std::thread::spawn(move || -> bool {
                b_bar.wait();
                let (_rt, maybe_new) = submit_or_steer_atomic(
                    &b_agent,
                    &b_slot,
                    "打开计算器".to_string(),
                    &b_cfg,
                )
                .unwrap();
                maybe_new.is_some()
            });

            let handled_as_steer = runner_thread.join().unwrap();
            let spawned_as_new_task = submit_thread.join().unwrap();
            // Exactly one of the two valid outcomes must occur — NEVER dropped, NEVER duplicated!
            assert_ne!(
                handled_as_steer, spawned_as_new_task,
                "expected exact handoff (steer={handled_as_steer}, new_task={spawned_as_new_task})"
            );
        }
    }
}
