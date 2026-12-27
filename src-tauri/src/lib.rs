mod agent;
mod app_launch;
mod completion;
mod config;
#[cfg(feature = "desktop-bench")]
mod desktop_bench;
#[cfg(test)]
mod desktop_domains_tests;
#[cfg(test)]
mod eval_harness;
mod interaction;
mod lifecycle;
mod observation;
mod selection;
mod ocr_engine;
mod playbook;
mod realtime;
mod realtime_ws;
mod stream_agent;
mod tray;
mod usage;
mod vision;
mod video_stream;
mod win_native;
mod workflow_memory;

use agent::TaskStepLog;
use config::{load_config, parse_bailian_csv, save_config_to_disk, AppConfig};
use realtime::{start_voice_session, stop_voice_session, VoiceSessionHandle};
use serde::{Deserialize, Serialize};
use std::sync::{
    atomic::{AtomicBool, Ordering},
    Mutex,
};
use std::time::{Duration, Instant};
use tauri::{
    AppHandle, Emitter, LogicalSize, Manager, PhysicalPosition, PhysicalSize, State, WindowEvent,
};
use tokio::sync::oneshot;
use win_native::{
    begin_native_drag, configure_overlay_hwnd, configure_pill_hwnd,
    get_primary_screen_size, is_current_process_elevated, relaunch_as_admin, send_mouse_click,
    send_mouse_move, send_unicode_text, show_window_no_activate, start_global_hooks,
    update_hook_flags, CaptureResult, HookSignal,
};

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RuntimeState {
    pub active: bool,
    pub task_id: Option<u64>,
    pub stop_generation: u64,
    pub pause_reason: Option<String>,
    pub voice_active: bool,
    pub command_bar_open: bool,
    pub is_elevated: bool,
    pub restricted_input: bool,
    pub mode: String, // "agent" | "guide"
    pub privacy_shield: bool,
    pub current_task: Option<String>,
    pub status_message: String,
    pub last_steps: Vec<TaskStepLog>,
    pub pending_confirmation: Option<ActionConfirmation>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ActionConfirmation {
    pub id: String,
    pub title: String,
    pub detail: String,
    pub risk_level: String, // "high" | "medium"
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct CursorTrail {
    pub id: u64,
    pub from_x: i32,
    pub from_y: i32,
    pub ctrl_x: i32,
    pub ctrl_y: i32,
    pub to_x: i32,
    pub to_y: i32,
    pub duration_ms: u64,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct OverlayDirective {
    pub active: bool,
    pub mode: String,
    pub cursor_x: Option<i32>,
    pub cursor_y: Option<i32>,
    pub cursor_trail: Option<CursorTrail>,
    pub click_ripple: bool,
    pub highlight_box: Option<HighlightBox>,
    pub subtitle: Option<String>,
    pub cursor_color: String,
    pub show_edge_glow: bool,
    pub show_subtitles: bool,
    pub opacity: f32,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct HighlightBox {
    pub x: i32,
    pub y: i32,
    pub width: i32,
    pub height: i32,
    pub label: String,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ConnectionTestResult {
    pub ok: bool,
    pub latency_ms: u64,
    pub models_count: usize,
    pub models: Vec<String>,
    pub has_realtime_omni: bool,
    pub has_fast_eye: bool,
    pub has_deep_planner: bool,
    pub message: String,
}

pub struct AppState {
    pub config: Mutex<AppConfig>,
    pub runtime: Mutex<RuntimeState>,
    pub runs: lifecycle::Runs,
    pub pill_positioned: AtomicBool,
    pub confirm_tx: Mutex<Option<oneshot::Sender<bool>>>,
    pub voice_session: Mutex<Option<VoiceSessionHandle>>,
}

impl AppState {
    pub fn new() -> Self {
        let cfg = load_config();
        update_hook_flags(None, cfg.double_esc_emergency_stop, 0);
        let elevated = is_current_process_elevated();
        Self {
            config: Mutex::new(cfg),
            runtime: Mutex::new(RuntimeState {
                active: false,
                task_id: None,
                stop_generation: 0,
                pause_reason: None,
                voice_active: false,
                command_bar_open: true,
                is_elevated: elevated,
                restricted_input: win_native::current_integrity().is_none_or(|level| level < 0x2000),
                mode: "agent".to_string(),
                privacy_shield: false,
                current_task: None,
                status_message: "就绪 — 直接输入任务回车执行，或点麦克风语音控制".to_string(),
                last_steps: Vec::new(),
                pending_confirmation: None,
            }),
            runs: Default::default(),
            pill_positioned: AtomicBool::new(false),
            confirm_tx: Mutex::new(None),
            voice_session: Mutex::new(None),
        }
    }

    fn runtime_snapshot(&self) -> RuntimeState {
        self.snapshot_locked(&self.runtime.lock().unwrap())
    }

    fn snapshot_locked(&self, runtime: &RuntimeState) -> RuntimeState {
        let mut rt = runtime.clone();
        let slot = self.runs.current.lock().unwrap();
        rt.task_id = slot.as_ref().map(|job| job.id);
        rt.pause_reason = slot
            .as_ref()
            .and_then(|job| job.pause_reason())
            .map(str::to_owned);
        rt
    }

    fn clear_confirmation(&self, rt: &mut RuntimeState) {
        rt.pending_confirmation = None;
        self.confirm_tx.lock().unwrap().take();
    }

    fn update_job(&self, app: &AppHandle, id: u64, update: impl FnOnce(&lifecycle::Job) -> bool) {
        {
            let mut rt = self.runtime.lock().unwrap();
            let slot = self.runs.current.lock().unwrap();
            let Some(job) = slot.as_ref().filter(|job| job.id == id) else {
                return;
            };
            if !update(job) {
                return;
            }
            self.clear_confirmation(&mut rt);
            rt.status_message = match job.pause_reason() {
                Some("mouse") => "鼠标已接管，点击继续或输入新指令",
                Some("manual") => "未收到有效语音指令，点击继续或输入新指令",
                Some("voice") => "已暂停，正在听取语音指令",
                Some(_) => "已暂停，等待输入纠偏指令",
                None => "正在重新观察桌面…",
            }
            .into();
        }
        self.sync_runtime_and_ui(app);
    }

    pub fn snapshot_summary(&self) -> (bool, bool, String, bool, String) {
        let rt = self.runtime.lock().unwrap();
        let cfg = self.config.lock().unwrap();
        (
            rt.active,
            rt.voice_active,
            rt.mode.clone(),
            rt.privacy_shield,
            cfg.realtime_model.clone(),
        )
    }

    pub fn push_step_log(&self, job:&lifecycle::Job, app: &AppHandle, log: TaskStepLog) {
        {
            let mut rt = self.runtime.lock().unwrap();
            if job.cancel.load(Ordering::SeqCst){return;}
            rt.last_steps.push(log);
            if rt.last_steps.len() > 8 {
                rt.last_steps.remove(0);
            }
        }
        let rt = self.runtime_snapshot();
        let _ = app.emit("runtime-state", &rt);
    }

    fn request_confirmation(
        &self,
        app: &AppHandle,
        owner: Option<(&lifecycle::Job, &lifecycle::Decision)>,
        conf: ActionConfirmation,
    ) -> oneshot::Receiver<bool> {
        let (tx,rx)=oneshot::channel();
        {
            let mut rt = self.runtime.lock().unwrap();
            if owner.is_some_and(|(job, decision)| !decision.valid_revision(job))
                || (owner.is_none() && rt.active)
            {
                return rx;
            }
            if owner.is_none() {
                rt.stop_generation = lifecycle::next_id();
            }
            let mut conf = conf;
            conf.id = format!("{}-{}", conf.id, lifecycle::next_id());
            *self.confirm_tx.lock().unwrap() = Some(tx);
            rt.command_bar_open = true;
            rt.pending_confirmation = Some(conf);
            rt.status_message = "等待你确认高危操作...".into();
        }
        self.sync_runtime_and_ui(app);
        rx
    }

    pub fn sync_runtime_and_ui(&self, app: &AppHandle) {
        let (rt, cfg) = {
            let runtime = self.runtime.lock().unwrap();
            let rt = self.snapshot_locked(&runtime);
            let cfg = self.config.lock().unwrap().clone();
            let mouse_job = rt.task_id.filter(|_| {
                cfg.physical_mouse_override
                    && rt.mode == "agent"
                    && !rt.privacy_shield
                    && rt.pause_reason.as_deref() != Some("mouse")
            });
            let armed = rt.active || rt.voice_active || rt.pending_confirmation.is_some();
            update_hook_flags(
                mouse_job,
                cfg.double_esc_emergency_stop,
                if armed { rt.stop_generation } else { 0 },
            );
            (rt, cfg)
        };

        let _ = app.emit("runtime-state", &rt);
        let _ = tray::build_tray(app);

        if let Some(overlay) = app.get_webview_window("overlay") {
            if rt.active && !rt.privacy_shield && rt.pause_reason.is_none() {
                let mon = video_stream::global_video_hub().resolved_target_monitor();
                let _ = setup_overlay_geometry(&overlay, cfg.exclude_overlay_from_capture, mon);
                let _ = overlay.show();
            } else {
                let _ = overlay.hide();
            }
        }

        if let Some(pill) = app.get_webview_window("pill") {
            if rt.command_bar_open || rt.active || rt.voice_active || rt.pending_confirmation.is_some()
            {
                let has_confirm = rt.pending_confirmation.is_some();
                let should_reset_pos = !self.pill_positioned.swap(true, Ordering::SeqCst);
                let _ = configure_pill_layout(
                    &pill,
                    cfg.exclude_overlay_from_capture,
                    has_confirm,
                    should_reset_pos,
                );
                // Show without stealing focus when actively running desktop tasks
                #[cfg(windows)]
                if rt.active {
                    if let Ok(hwnd) = pill.hwnd() {
                        show_window_no_activate(hwnd.0 as isize);
                    }
                } else {
                    let _ = pill.show();
                }
                #[cfg(not(windows))]
                let _ = pill.show();
            } else {
                let _ = pill.hide();
            }
        }

        if !rt.active || rt.privacy_shield || rt.pause_reason.is_some() {
            let directive = OverlayDirective {
                active: false,
                mode: rt.mode.clone(),
                cursor_x: None,
                cursor_y: None,
                cursor_trail: None,
                click_ripple: false,
                highlight_box: None,
                subtitle: None,
                cursor_color: cfg.cursor_color,
                show_edge_glow: cfg.show_edge_glow,
                show_subtitles: cfg.show_subtitles,
                opacity: cfg.overlay_opacity,
            };
            let _ = app.emit("overlay-directive", &directive);
        }
    }

    pub fn set_mode(&self, app: &AppHandle, mode: &str) {
        {
            let mut rt = self.runtime.lock().unwrap();
            if rt.mode!=mode && rt.active {
                self.runs.stop();
                self.confirm_tx.lock().unwrap().take();
                rt.pending_confirmation=None;
                rt.current_task=None;
                rt.active=false;
            }
            rt.mode = mode.to_string();
            rt.status_message = if mode == "guide" {
                "屏幕引导模式（仅在透明层高亮框出目标，不接管键鼠）".to_string()
            } else {
                "代理执行模式（自动操控键鼠完成任务）".to_string()
            };
        }
        self.sync_runtime_and_ui(app);
    }

    pub fn toggle_privacy(&self, app: &AppHandle) {

        {
            let mut rt = self.runtime.lock().unwrap();
            rt.privacy_shield = !rt.privacy_shield;
            if rt.privacy_shield {
                realtime::stop_locked(self, &mut rt);
                self.runs.stop();
                self.confirm_tx.lock().unwrap().take();
                rt.pending_confirmation=None;
                rt.current_task=None;
                rt.active = false;
                rt.status_message = "隐私遮蔽已开启 — 已暂停屏幕采集与操作".to_string();
            } else {
                rt.status_message = "隐私遮蔽已关闭 — 就绪".to_string();
            }
        }
        self.sync_runtime_and_ui(app);
    }
}

pub fn open_settings_window(app: &AppHandle) {
    if let Some(win) = app.get_webview_window("settings") {
        let _ = win.unminimize();
        let _ = win.center();
        let _ = win.show();
        let _ = win.set_focus();
    }
}

pub fn open_command_bar(app: &AppHandle) {
    let state = app.state::<AppState>();
    {
        let mut rt = state.runtime.lock().unwrap();
        rt.command_bar_open = true;
    }
    state.sync_runtime_and_ui(app);
    if let Some(pill) = app.get_webview_window("pill") {
        let _ = pill.set_focus();
        let _ = app.emit("focus-command-input", true);
    }
}

pub fn toggle_command_bar(app: &AppHandle) {
    let state = app.state::<AppState>();
    let should_open = {
        let mut rt = state.runtime.lock().unwrap();
        if rt.active || rt.voice_active {
            // If busy, clicking Alt+Space opens/focuses bar instead of hiding
            rt.command_bar_open = true;
            true
        } else {
            rt.command_bar_open = !rt.command_bar_open;
            rt.command_bar_open
        }
    };
    state.sync_runtime_and_ui(app);
    if should_open {
        if let Some(pill) = app.get_webview_window("pill") {
            let _ = pill.set_focus();
            let _ = app.emit("focus-command-input", true);
        }
    }
}

enum StopSource {
    Explicit,
    Hook(u64),
    Window(u64),
}

pub fn trigger_emergency_stop(app: &AppHandle, reason: &str) {
    stop_runtime(app, reason, StopSource::Explicit);
}

#[tauri::command]
fn window_escape_stop(app: AppHandle, generation: u64) {
    stop_runtime(&app, "窗口内双击 Esc", StopSource::Window(generation));
}

fn stop_runtime(app: &AppHandle, reason: &str, source: StopSource) {
    let state = app.state::<AppState>();
    {
        let mut rt = state.runtime.lock().unwrap();
        match source {
            StopSource::Hook(id) if !win_native::stop_pending_for(id) => return,
            StopSource::Hook(id) if id != rt.stop_generation => {
                win_native::consume_stop();
                // An old hook event raced the reservation of a new job. Re-arm
                // its watcher and wake any waiters that saw the old barrier.
                if let Some(job) = state.runs.current.lock().unwrap().as_ref() {
                    job.changed();
                }
                drop(rt);
                state.sync_runtime_and_ui(app);
                return;
            }
            StopSource::Window(generation) if generation != rt.stop_generation
                || !state.config.lock().unwrap().double_esc_emergency_stop
                || !(rt.active || rt.voice_active || rt.pending_confirmation.is_some()) => return,
            _ => (),
        }
        rt.stop_generation = lifecycle::next_id();
        state.runs.stop();
        realtime::stop_locked(&state, &mut rt);
        state.clear_confirmation(&mut rt);
        rt.active = false;
        rt.current_task = None;
        rt.status_message = format!("已紧急停止：{reason}");
        win_native::consume_stop();
    }
    state.sync_runtime_and_ui(app);
}

#[tauri::command]
fn get_hook_status() -> win_native::HookStatus {
    win_native::hook_status()
}

#[tauri::command]
fn list_monitors() -> Vec<win_native::MonitorInfo> {
    win_native::list_monitors()
}

fn setup_overlay_geometry(
    overlay: &tauri::WebviewWindow,
    exclude_from_capture: bool,
    mon: win_native::MonitorRect,
) -> Result<(), String> {
    let _ = overlay.set_position(PhysicalPosition::new(mon.x, mon.y));
    let _ = overlay.set_size(PhysicalSize::new(mon.width.max(640), mon.height.max(480)));
    let _ = overlay.set_ignore_cursor_events(true);
    #[cfg(windows)]
    if let Ok(hwnd) = overlay.hwnd() {
        configure_overlay_hwnd(hwnd.0 as isize, exclude_from_capture)?;
    }
    Ok(())
}

fn configure_pill_layout(
    pill: &tauri::WebviewWindow,
    exclude_from_capture: bool,
    expanded_for_confirm: bool,
    reset_to_top_center: bool,
) -> Result<(), String> {
    let w_logical: f64 = 500.0;
    let h_logical: f64 = if expanded_for_confirm { 156.0 } else { 54.0 };
    let _ = pill.set_size(LogicalSize::new(w_logical, h_logical));

    if reset_to_top_center {
        if let Ok(Some(mon)) = pill.primary_monitor() {
            let scale = mon.scale_factor();
            let wa = mon.work_area();
            let pw = (w_logical * scale).round() as i32;
            let margin_top = (14.0 * scale).round() as i32;
            let x = wa.position.x + ((wa.size.width as i32) - pw) / 2;
            let y = wa.position.y + margin_top;
            let _ = pill.set_position(PhysicalPosition::new(x.max(wa.position.x), y));
        } else {
            let (sw, _sh) = get_primary_screen_size();
            let x = ((sw - 500) / 2).max(20);
            let _ = pill.set_position(PhysicalPosition::new(x, 14));
        }
    }

    #[cfg(windows)]
    if let Ok(hwnd) = pill.hwnd() {
        configure_pill_hwnd(hwnd.0 as isize, exclude_from_capture)?;
    }
    Ok(())
}

pub async fn run_overlay_demo(app: AppHandle) -> Result<(), String> {
    let cfg = app.state::<AppState>().config.lock().unwrap().clone();
    let mon = win_native::resolve_target_monitor(&cfg.capture_monitor, None);
    let (sw, sh) = (mon.width as i32, mon.height as i32);

    if let Some(overlay) = app.get_webview_window("overlay") {
        let _ = setup_overlay_geometry(&overlay, cfg.exclude_overlay_from_capture, mon);
        let _ = overlay.show();
    }

    let steps = [
        (
            sw / 2 - 180,
            sh / 2 - 90,
            false,
            None,
            "正在实时观察桌面画面（Overlay 鼠标完全穿透）...",
        ),
        (
            sw / 2 + 120,
            sh / 2 - 20,
            false,
            Some(HighlightBox {
                x: sw / 2 + 40,
                y: sh / 2 - 60,
                width: 180,
                height: 76,
                label: "目标按钮 · 引导高亮".to_string(),
            }),
            "定位到目标控件 — 引导模式高亮框选",
        ),
        (
            sw / 2 + 120,
            sh / 2 - 20,
            true,
            Some(HighlightBox {
                x: sw / 2 + 40,
                y: sh / 2 - 60,
                width: 180,
                height: 76,
                label: "模拟点击涟漪".to_string(),
            }),
            "执行点击动效（WDA_EXCLUDEFROMCAPTURE 已防自激）",
        ),
    ];

    let mut prev_pos: Option<(i32, i32)> = None;
    for (cx, cy, ripple, hbox, sub) in steps {
        let cursor_trail = prev_pos.and_then(|(sx, sy)| {
            let traj = win_native::compute_cursor_trajectory(sx, sy, cx, cy);
            (traj.duration_ms > 0).then(|| CursorTrail {
                id: lifecycle::next_id(),
                from_x: traj.from_x,
                from_y: traj.from_y,
                ctrl_x: traj.ctrl_x,
                ctrl_y: traj.ctrl_y,
                to_x: traj.to_x,
                to_y: traj.to_y,
                duration_ms: traj.duration_ms,
            })
        });
        prev_pos = Some((cx, cy));
        let d = OverlayDirective {
            active: true,
            mode: "guide".to_string(),
            cursor_x: Some(cx),
            cursor_y: Some(cy),
            cursor_trail,
            click_ripple: ripple,
            highlight_box: hbox,
            subtitle: Some(sub.to_string()),
            cursor_color: cfg.cursor_color.clone(),
            show_edge_glow: cfg.show_edge_glow,
            show_subtitles: cfg.show_subtitles,
            opacity: cfg.overlay_opacity,
        };
        let _ = app.emit("overlay-directive", &d);
        tokio::time::sleep(Duration::from_millis(1250)).await;
    }

    let rt_active = app.state::<AppState>().runtime.lock().unwrap().active;
    if !rt_active {
        if let Some(overlay) = app.get_webview_window("overlay") {
            let _ = overlay.hide();
        }
    }
    Ok(())
}

// ---------- Tauri Commands ----------

#[tauri::command]
fn get_config(state: State<'_, AppState>) -> AppConfig {
    state.config.lock().unwrap().clone()
}

#[tauri::command]
fn save_config(
    app: AppHandle,
    state: State<'_, AppState>,
    new_config: AppConfig,
) -> Result<(), String> {
    save_config_to_disk(&new_config)?;
    {
        let mut cfg = state.config.lock().unwrap();
        *cfg = new_config.clone();
    }
    video_stream::global_video_hub().configure(&new_config);
    if let Some(overlay) = app.get_webview_window("overlay") {
        let mon = win_native::resolve_target_monitor(&new_config.capture_monitor, None);
        let _ = setup_overlay_geometry(&overlay, new_config.exclude_overlay_from_capture, mon);
    }
    if let Some(pill) = app.get_webview_window("pill") {
        let has_confirm = state.runtime.lock().unwrap().pending_confirmation.is_some();
        let _ = configure_pill_layout(&pill, new_config.exclude_overlay_from_capture, has_confirm, false);
    }
    state.sync_runtime_and_ui(&app);
    Ok(())
}

#[tauri::command]
fn import_bailian_csv(
    app: AppHandle,
    state: State<'_, AppState>,
    csv_path: String,
) -> Result<AppConfig, String> {
    let cur = state.config.lock().unwrap().clone();
    let updated = parse_bailian_csv(&csv_path, &cur)?;
    save_config_to_disk(&updated)?;
    {
        let mut cfg = state.config.lock().unwrap();
        *cfg = updated.clone();
    }
    state.sync_runtime_and_ui(&app);
    Ok(updated)
}

#[tauri::command]
fn get_runtime_state(state: State<'_, AppState>) -> RuntimeState {
    state.runtime_snapshot()
}

#[tauri::command]
fn set_active(app: AppHandle, active: bool) {
    if active {
        open_command_bar(&app);
    } else {
        trigger_emergency_stop(&app, "用户手动停止");
    }
}

#[tauri::command]
fn start_pill_drag(app: AppHandle) {
    #[cfg(windows)]
    if let Some(pill) = app.get_webview_window("pill") {
        if let Ok(hwnd) = pill.hwnd() {
            begin_native_drag(hwnd.0 as isize);
        }
    }
}

#[tauri::command]
fn hide_command_bar(app: AppHandle, state: State<'_, AppState>) {
    {
        let mut rt = state.runtime.lock().unwrap();
        rt.command_bar_open = false;
    }
    state.sync_runtime_and_ui(&app);
}

#[tauri::command]
fn set_mode(app: AppHandle, state: State<'_, AppState>, mode: String) {
    state.set_mode(&app, &mode);
}

#[tauri::command]
fn submit_task(app: AppHandle, task: String, task_id: Option<u64>) -> Result<(), String> {
    let trimmed = task.trim().to_string();
    if trimmed.is_empty() {
        return Err("请输入任务内容".to_string());
    }
    let run = lifecycle::submit(app, trimmed, lifecycle::Source::Keyboard(task_id))?;
    tauri::async_runtime::spawn(async move {
        if let Err(e) = run.await {
            crate::agent::append_agent_log(&format!("=== END TASK (err): {e} ==="));
        }
    });
    Ok(())
}

#[tauri::command]
fn steer_task(app: AppHandle, state: State<'_, AppState>, instruction: String) -> Result<(), String> {
    let trimmed = instruction.trim().to_string();
    if trimmed.is_empty() {
        return Ok(());
    }
    let id = state
        .runtime_snapshot()
        .task_id
        .ok_or("当前没有运行中的任务")?;
    submit_task(app, trimmed, Some(id))
}

#[tauri::command]
fn set_user_typing_pause(app: AppHandle, state: State<'_, AppState>, task_id: u64, paused: bool) {
    state.update_job(&app, task_id, |job| {
        if paused {
            job.pause(lifecycle::Pause::Typing)
        } else {
            job.unpause(lifecycle::Pause::Typing)
        }
    });
}

#[tauri::command]
fn resume_task(app: AppHandle, state: State<'_, AppState>, task_id: u64) {
    state.update_job(&app, task_id, |job| {
        if !matches!(job.pause_reason(), Some("mouse" | "manual")) {
            return false;
        }
        job.resume_manual();
        true
    });
}

fn handle_mouse_motion(app: AppHandle, id: u64) {
    tauri::async_runtime::spawn(async move {
        // The hook already blocks native input. Give a motion toward the pill a
        // short landing window without delaying Esc on the dispatcher thread.
        let mut distance = win_native::distance_to_pill();
        for _ in 0..4 {
            tokio::time::sleep(Duration::from_millis(220)).await;
            if !win_native::mouse_pending(id) || win_native::reached_pill(id) {
                break;
            }
            // Extend only while approaching the live pill. Input stays blocked
            // throughout, even on long trajectories across a high-DPI desktop.
            let next = win_native::distance_to_pill();
            if !distance.zip(next).is_some_and(|(a, b)| a.saturating_sub(b) >= 12) {
                break;
            }
            distance = next;
        }
        app.state::<AppState>().update_job(&app, id, |job| {
            if !win_native::mouse_pending(id) {
                return false;
            }
            let takeover = !win_native::reached_pill(id);
            if takeover {
                job.pause(lifecycle::Pause::Mouse);
            }
            win_native::finish_mouse_gesture(id);
            job.mouse_settled();
            takeover
        });
    });
}

#[tauri::command]
fn restart_as_admin(app: AppHandle) -> Result<(), String> {
    win_native::release_single_instance_guard();
    if let Err(e) = relaunch_as_admin() {
        let _ = win_native::acquire_single_instance_with_retry(200);
        return Err(e);
    }
    app.exit(0);
    Ok(())
}

#[tauri::command]
fn toggle_voice(app: AppHandle, state: State<'_, AppState>) -> Result<bool, String> {
    let currently = state.runtime.lock().unwrap().voice_active;
    if currently {
        stop_voice_session(&app);
        Ok(false)
    } else {
        start_voice_session(app)?;
        Ok(true)
    }
}

#[tauri::command]
fn emergency_stop(app: AppHandle, reason: Option<String>) {
    trigger_emergency_stop(&app, reason.as_deref().unwrap_or("用户点击停止"));
}

#[tauri::command]
fn open_settings(app: AppHandle) {
    open_settings_window(&app);
}

#[tauri::command]
async fn demo_overlay(app: AppHandle) -> Result<(), String> {
    run_overlay_demo(app).await
}

#[tauri::command]
fn test_capture_screen(state: State<'_, AppState>) -> Result<CaptureResult, String> {
    let cfg = state.config.lock().unwrap().clone();
    let mon = win_native::resolve_target_monitor(&cfg.capture_monitor, None);
    win_native::capture_screen_for_monitor(mon, cfg.capture_max_width)
}

#[tauri::command]
async fn test_send_input(
    action: String,
    x: Option<i32>,
    y: Option<i32>,
    text: Option<String>,
) -> Result<String, String> {
    match action.as_str() {
        "move" => {
            let (sw, sh) = get_primary_screen_size();
            let tx = x.unwrap_or(sw / 2);
            let ty = y.unwrap_or(sh / 2);
            tokio::task::spawn_blocking(move || send_mouse_move(tx, ty))
                .await
                .map_err(|_| "鼠标自检线程异常")??;
            Ok(format!("已确认光标到达 ({tx}, {ty})"))
        }
        "click" => {
            let (sw, sh) = get_primary_screen_size();
            let tx = x.unwrap_or(sw / 2);
            let ty = y.unwrap_or(sh / 2);
            send_mouse_click(tx, ty, false, false)?;
            Ok(format!("已检测到 ({tx}, {ty}) 处的点击事件，请核对目标窗口的响应"))
        }
        "type" => {
            let content = text.unwrap_or_else(|| "LiteSkydive OK".to_string());
            send_unicode_text(&content, None)?;
            Ok(format!("已通过 Win32 SendInput 注入文本: {content}"))
        }
        _ => Err(format!("未知测试动作: {action}")),
    }
}

#[tauri::command]
fn trigger_demo_confirmation(app: AppHandle, state: State<'_, AppState>) {
    let _rx = state.request_confirmation(
        &app, None,
        ActionConfirmation {
            id: "demo-confirm-1".to_string(),
            title: "高危操作确认：发送邮件".to_string(),
            detail: "即将点击 Gmail「发送」按钮，将草稿发送给外部收件人，是否允许？".to_string(),
            risk_level: "high".to_string(),
        },
    );
}

#[tauri::command]
fn resolve_confirmation(app:AppHandle,state:State<'_,AppState>,approved:bool,id:String){
    {
        let mut rt=state.runtime.lock().unwrap();
        if !rt.pending_confirmation.as_ref().is_some_and(|c|c.id==id){return;}
        if let Some(tx)=state.confirm_tx.lock().unwrap().take(){let _=tx.send(approved);}
        rt.pending_confirmation = None;
        rt.status_message = if approved {
            "用户已批准高危操作，继续执行".to_string()
        } else {
            "用户已拒绝高危操作，已安全拦截".to_string()
        };
    }
    state.sync_runtime_and_ui(&app);
}

#[tauri::command]
fn get_usage_stats() -> usage::UsageStatsSnapshot {
    usage::get_usage_snapshot()
}

#[tauri::command]
fn reset_usage_stats(app: AppHandle) -> usage::UsageStatsSnapshot {
    usage::reset_usage_stats(Some(&app))
}

#[tauri::command]
async fn test_bailian_connection(
    state: State<'_, AppState>,
    provider_id: Option<String>,
) -> Result<ConnectionTestResult, String> {
    let mut cfg = state.config.lock().unwrap().clone();
    cfg.normalize();
    let pid = provider_id.unwrap_or_else(|| "bailian".to_string());
    let Some(prov) = cfg.get_provider(&pid).cloned() else {
        return Ok(ConnectionTestResult {
            ok: false,
            latency_ms: 0,
            models_count: 0,
            models: Vec::new(),
            has_realtime_omni: false,
            has_fast_eye: false,
            has_deep_planner: false,
            message: format!("未找到服务商配置：{pid}"),
        });
    };
    let is_local = prov.id == "ollama"
        || prov.api_base.contains("localhost")
        || prov.api_base.contains("127.0.0.1");
    if prov.api_key.trim().is_empty() && !is_local {
        return Ok(ConnectionTestResult {
            ok: false,
            latency_ms: 0,
            models_count: 0,
            models: Vec::new(),
            has_realtime_omni: false,
            has_fast_eye: false,
            has_deep_planner: false,
            message: format!("请先填写 {} 的 API Key", prov.name),
        });
    }

    let url = format!("{}/models", prov.api_base.trim().trim_end_matches('/'));
    let client = reqwest::Client::builder()
        .timeout(Duration::from_secs(10))
        .build()
        .map_err(|e| format!("初始化 HTTP 客户端失败: {e}"))?;

    let t0 = Instant::now();
    let mut req = client.get(&url);
    if !prov.api_key.trim().is_empty() {
        req = req.bearer_auth(prov.api_key.trim());
    }
    let resp = req
        .send()
        .await
        .map_err(|e| format!("连接 {} 失败: {e}", prov.name))?;
    let latency_ms = t0.elapsed().as_millis() as u64;
    let status = resp.status();
    let body = resp.text().await.unwrap_or_default();

    if !status.is_success() {
        let hint = if status.as_u16() == 404 || status.as_u16() == 405 {
            format!(
                "接口已可达（{latency_ms}ms），但 {} 未开放标准 /models 列表接口（HTTP {status}），可直接使用下方推荐预设或手填模型 ID",
                prov.name
            )
        } else {
            format!(
                "HTTP {status}: {}",
                body.chars().take(180).collect::<String>()
            )
        };
        return Ok(ConnectionTestResult {
            ok: status.as_u16() == 404 || status.as_u16() == 405,
            latency_ms,
            models_count: 0,
            models: Vec::new(),
            has_realtime_omni: false,
            has_fast_eye: false,
            has_deep_planner: false,
            message: hint,
        });
    }

    let json: serde_json::Value = serde_json::from_str(&body).unwrap_or_default();
    let mut ids: Vec<String> = Vec::new();
    if let Some(arr) = json.get("data").and_then(|d| d.as_array()) {
        for m in arr {
            if let Some(id) = m.get("id").and_then(|v| v.as_str()) {
                if !id.trim().is_empty() {
                    ids.push(id.trim().to_string());
                }
            }
        }
    } else if let Some(arr) = json.get("models").and_then(|d| d.as_array()) {
        // Ollama native /api/tags or similar shape
        for m in arr {
            if let Some(id) = m
                .get("id")
                .or_else(|| m.get("name"))
                .and_then(|v| v.as_str())
            {
                if !id.trim().is_empty() {
                    ids.push(id.trim().to_string());
                }
            }
        }
    }
    ids.sort();
    ids.dedup();

    // Persist fetched model list into config.providers[pid].cached_models
    if !ids.is_empty() {
        let mut guard = state.config.lock().unwrap();
        guard.normalize();
        if let Some(p) = guard.providers.iter_mut().find(|p| p.id == pid) {
            p.cached_models = ids.clone();
        }
        let _ = save_config_to_disk(&guard);
    }

    let has_realtime = ids.iter().any(|id| id == &cfg.realtime_model);
    let has_fast = ids.iter().any(|id| id == &cfg.fast_eye_model);
    let has_deep = ids.iter().any(|id| id == &cfg.deep_planner_model);

    Ok(ConnectionTestResult {
        ok: true,
        latency_ms,
        models_count: ids.len(),
        models: ids.clone(),
        has_realtime_omni: has_realtime,
        has_fast_eye: has_fast,
        has_deep_planner: has_deep,
        message: format!(
            "连接成功！已实时拉取 {} 个可用模型并更新至下拉菜单（{}ms）",
            ids.len(),
            latency_ms
        ),
    })
}

pub fn run() {
    #[cfg(feature = "desktop-bench")]
    if !desktop_bench::prepare() {
        return;
    }
    if !win_native::acquire_single_instance_with_retry(1500) {
        agent::append_agent_log(
            "[startup] another LiteSkydive instance is already running; exiting cleanly",
        );
        return;
    }
    if let Some(wv2_dir) = win_native::configure_isolated_webview2_user_data_folder() {
        agent::append_agent_log(&format!(
            "[startup] elevated={} integrity_rid={:?} webview2_udf={}",
            is_current_process_elevated(),
            win_native::current_integrity(),
            wv2_dir.display()
        ));
    }

    let context = tauri::generate_context!();
    #[cfg(feature = "desktop-bench")]
    let context = {
        // The fixture owns the desktop. A new worker must not create WebView windows.
        let mut context = context;
        context.config_mut().app.windows.clear();
        context
    };
    tauri::Builder::default()
        .manage(AppState::new())
        .setup(|app| {
            let handle = app.handle().clone();

            #[cfg(not(feature = "desktop-bench"))]
            tray::build_tray(&handle)?;

            let cfg = app.state::<AppState>().config.lock().unwrap().clone();
            video_stream::global_video_hub().configure(&cfg);
            if let Some(overlay) = app.get_webview_window("overlay") {
                let mon = win_native::resolve_target_monitor(&cfg.capture_monitor, None);
                let _ = setup_overlay_geometry(&overlay, cfg.exclude_overlay_from_capture, mon);
            }
            #[cfg(not(feature = "desktop-bench"))]
            if let Some(pill) = app.get_webview_window("pill") {
                app.state::<AppState>().pill_positioned.store(true, Ordering::SeqCst);
                let _ = configure_pill_layout(&pill, cfg.exclude_overlay_from_capture, false, true);
                let _ = pill.show();
            }

            if let Some(settings) = app.get_webview_window("settings") {
                let s_clone = settings.clone();
                settings.on_window_event(move |event| {
                    if let WindowEvent::CloseRequested { api, .. } = event {
                        api.prevent_close();
                        let _ = s_clone.hide();
                    }
                });
            }

            #[cfg(windows)]
            start_global_hooks(handle.clone(), |app_h, sig: HookSignal| {
                match sig.kind.as_str() {
                    "double_esc" => stop_runtime(app_h, "检测到双击 Esc", StopSource::Hook(sig.job_id)),
                    "wake_shortcut" => toggle_command_bar(app_h),
                    "physical_mouse_override" => handle_mouse_motion(app_h.clone(), sig.job_id),
                    _ => {}
                }
            });

            #[cfg(feature = "desktop-bench")]
            desktop_bench::start(handle);
            Ok(())
        })
        .invoke_handler(tauri::generate_handler![
            get_config,
            vision::probe_vision,
            save_config,
            import_bailian_csv,
            get_runtime_state,
            get_hook_status,
            list_monitors,
            window_escape_stop,
            set_active,
            start_pill_drag,
            hide_command_bar,
            set_mode,
            submit_task,
            steer_task,
            set_user_typing_pause,
            resume_task,
            restart_as_admin,
            toggle_voice,
            emergency_stop,
            open_settings,
            demo_overlay,
            test_capture_screen,
            test_send_input,
            trigger_demo_confirmation,
            resolve_confirmation,
            test_bailian_connection,
            playbook::list_playbooks,
            playbook::update_playbook,
            playbook::reset_playbook_health,
            workflow_memory::list_workflows,
            workflow_memory::save_workflow,
            workflow_memory::delete_workflow,
            get_usage_stats,
            reset_usage_stats,
        ])
        .run(context)
        .expect("error while running LiteSkydive");
}
