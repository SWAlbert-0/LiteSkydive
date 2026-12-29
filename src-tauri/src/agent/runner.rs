use base64::engine::general_purpose::STANDARD as BASE64;
use base64::Engine;
use image::RgbImage;
use std::future::Future;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tauri::{AppHandle, Emitter, Manager};
use tokio::sync::mpsc;
use tokio::task::JoinHandle;

use crate::agent::executor::{execute_primitive, match_privacy_blacklist};
use crate::agent::guard::{
    decide_verify_outcome, evaluate_high_risk, should_verify_completion, BudgetExceedKind,
    BudgetGuard, HighRiskHit, StagnationTracker, VerifyDecision, MAX_VERIFY_REJECTS,
};
use crate::agent::{
    AgentController, HighlightBox, OverlayDirective, PointerTrailPayload, TaskStepLog,
    UserPromptCard, UserPromptOption,
};
use crate::app::{
    broadcast_runtime_state_ext, hide_overlay_if_gen_ext, show_overlay_ext, show_pill_ext, AppState,
};
use crate::config::AppConfig;
use crate::model::planner::{self, PlannerContext};
use crate::model::session::{open_controller_session, ModelSession, ToolResultPayload};
use crate::model::tools::build_controller_system_prompt;
use crate::model::{Action, SessionEvent, TokenUsage, ToolReceipt, TurnContext};
use crate::platform::capture::{self, MonitorInfo};
use crate::platform::input;
use crate::platform::privilege;
use crate::platform::uia;
use crate::telemetry;
use crate::telemetry::trace::TraceRecorder;

/// Control commands delivered from UI/Hooks into the live dual-channel task runner.
#[derive(Debug, Clone)]
pub enum RunnerCommand {
    Steer(String),
    Resume,
    PromptResolved { id: String, choice: String },
    Interrupt,
    Stop,
}

#[derive(Default)]
struct LatestFrame {
    rgb: Option<RgbImage>,
    jpeg: Option<Vec<u8>>,
    capture_ms: u64,
}

struct HotStreamHandle {
    stop_flag: Arc<AtomicBool>,
    last_action_ms: Arc<AtomicU64>,
    latest_frame: Arc<Mutex<LatestFrame>>,
    epoch: Instant,
    task_handle: Option<JoinHandle<()>>,
}

impl HotStreamHandle {
    fn mark_action_burst(&self) {
        self.last_action_ms
            .store(self.epoch.elapsed().as_millis() as u64, Ordering::Relaxed);
    }

    fn stop(&mut self) {
        self.stop_flag.store(true, Ordering::Release);
        if let Some(h) = self.task_handle.take() {
            h.abort();
        }
    }

    /// Immediately wipes any cached desktop pixels (invoked on privacy shield / blacklist hit, P0-03).
    fn clear_cache(&self) {
        if let Ok(mut g) = self.latest_frame.lock() {
            g.rgb = None;
            g.jpeg = None;
            g.capture_ms = 0;
        }
    }

    fn snapshot_latest(&self) -> (Option<RgbImage>, Option<Vec<u8>>, u64) {
        let g = self.latest_frame.lock().unwrap();
        (g.rgb.clone(), g.jpeg.clone(), g.capture_ms)
    }
}

/// P1-06: guarantees background capture task never leaks if dropped on an early error return.
impl Drop for HotStreamHandle {
    fn drop(&mut self) {
        self.stop_flag.store(true, Ordering::Release);
        if let Some(h) = self.task_handle.take() {
            h.abort();
        }
    }
}

struct PendingHighRisk {
    call_id: String,
    action: Action,
    reason: String,
    hit: HighRiskHit,
    paused_at: Instant,
    paused_revision: u64,
    paused_interruption_seq: u64,
    model_note: String,
}

struct PendingVerifyFinish {
    call_id: String,
    summary: String,
}

enum PendingBudgetKind {
    Steps,
    Cost(BudgetExceedKind),
}

#[derive(Debug)]
enum SafeCaptureError {
    PrivacyShield,
    PrivacyBlacklist(String),
    Inactive,
    Failed(String),
}

/// Unified privacy check before/after any screen capture or transmission (P0-03).
fn check_privacy_gate(
    cfg: &AppConfig,
    agent: &AgentController,
    allow_privacy_once: bool,
    task_id: u64,
) -> Result<(), SafeCaptureError> {
    let rt = agent.snapshot();
    if !rt.active || rt.task_id != Some(task_id) {
        return Err(SafeCaptureError::Inactive);
    }
    if rt.privacy_shield {
        return Err(SafeCaptureError::PrivacyShield);
    }
    if !allow_privacy_once {
        if let Some(fg) = privilege::foreground_window_info() {
            if let Some(matched) = match_privacy_blacklist(&fg, &cfg.privacy_blacklist) {
                return Err(SafeCaptureError::PrivacyBlacklist(matched));
            }
        }
    }
    Ok(())
}

/// Unified privacy-gated desktop JPEG capture used by initial turn, resume, steer,
/// Planner consultation, completion verification, and reconnect (P0-03).
async fn capture_safe_jpeg_bytes(
    cfg: &AppConfig,
    agent: &Arc<AgentController>,
    allow_privacy_once: bool,
    task_id: u64,
) -> Result<Vec<u8>, SafeCaptureError> {
    check_privacy_gate(cfg, agent, allow_privacy_once, task_id)?;

    let selector = cfg.capture_monitor.clone();
    let max_w = cfg.capture_max_width.min(1280).max(960);
    let jpg = tokio::task::spawn_blocking(move || -> Result<Vec<u8>, String> {
        let raw = capture::capture_raw_frame(&selector)?;
        let (jpg, _, _) = capture::encode_rgb_to_jpeg_bytes(&raw.rgb, max_w, 80)?;
        Ok(jpg)
    })
    .await
    .map_err(|e| SafeCaptureError::Failed(format!("采屏线程异常: {e}")))?
    .map_err(SafeCaptureError::Failed)?;

    // Post-capture privacy re-check: discard immediately if privacy tripped mid-capture
    check_privacy_gate(cfg, agent, allow_privacy_once, task_id)?;
    Ok(jpg)
}

/// Spawns Channel 1 (Continuous Hot-Stream Capture) feeding frames into `session`.
/// - P1-07: Separate `last_capture_at` and `last_pushed_at` timestamps; lazy JPEG encoding only when needed.
/// - P0-03: Pre- and post-capture privacy checks; clears cache immediately on privacy hits.
fn spawn_hot_stream(
    session: Arc<dyn ModelSession>,
    cfg: AppConfig,
    agent: Arc<AgentController>,
    task_id: u64,
    privacy_hit_tx: mpsc::UnboundedSender<String>,
    allow_privacy_once: Arc<AtomicBool>,
) -> HotStreamHandle {
    let stop_flag = Arc::new(AtomicBool::new(false));
    let last_action_ms = Arc::new(AtomicU64::new(0));
    let latest_frame = Arc::new(Mutex::new(LatestFrame::default()));
    let epoch = Instant::now();

    let t_stop = stop_flag.clone();
    let t_last_act = last_action_ms.clone();
    let t_latest = latest_frame.clone();
    let t_allow_priv = allow_privacy_once.clone();
    let t_priv_tx = privacy_hit_tx.clone();

    let task_handle = tokio::spawn(async move {
        let mut prev_rgb: Option<RgbImage> = None;
        let mut prev_window: Option<(isize, String)> = None;
        let mut last_capture_at = Instant::now() - Duration::from_secs(10);
        let mut last_pushed_at = Instant::now() - Duration::from_secs(10);

        while !t_stop.load(Ordering::Acquire) {
            let rt = agent.snapshot();
            if !rt.active || rt.task_id != Some(task_id) {
                break;
            }

            if rt.privacy_shield || rt.pause_reason.is_some() || rt.pending_prompt.is_some() {
                if rt.privacy_shield {
                    if let Ok(mut g) = t_latest.lock() {
                        g.rgb = None;
                        g.jpeg = None;
                    }
                    session.clear_cached_frame().await;
                }
                tokio::time::sleep(Duration::from_millis(120)).await;
                continue;
            }

            let fg = privilege::foreground_window_info();
            if let Some(ref fg_info) = fg {
                if !t_allow_priv.load(Ordering::Acquire) {
                    if let Some(matched) = match_privacy_blacklist(fg_info, &cfg.privacy_blacklist)
                    {
                        if let Ok(mut g) = t_latest.lock() {
                            g.rgb = None;
                            g.jpeg = None;
                        }
                        session.clear_cached_frame().await;
                        let _ = t_priv_tx.send(matched);
                        tokio::time::sleep(Duration::from_millis(180)).await;
                        continue;
                    }
                }
            }

            let window_sig = fg.as_ref().map(|f| (f.hwnd, f.title.clone()));
            let window_switched = window_sig.is_some() && window_sig != prev_window;

            let now_ms = epoch.elapsed().as_millis() as u64;
            let in_burst = now_ms.saturating_sub(t_last_act.load(Ordering::Relaxed)) < 1600;
            let target_fps = if in_burst {
                cfg.active_fps.clamp(1.0, 10.0)
            } else {
                cfg.idle_fps.clamp(0.5, 3.0)
            };
            let min_interval = Duration::from_millis((1000.0 / target_fps) as u64);

            // P1-07: rate-limit ACTUAL screen captures via `last_capture_at` (not `last_pushed_at`)
            if !window_switched && last_capture_at.elapsed() < min_interval {
                tokio::time::sleep(Duration::from_millis(50)).await;
                continue;
            }

            let selector = cfg.capture_monitor.clone();
            last_capture_at = Instant::now();
            let raw_cap = tokio::task::spawn_blocking(move || -> Result<(RgbImage, u64), String> {
                let raw = capture::capture_raw_frame(&selector)?;
                Ok((raw.rgb, raw.capture_ms))
            })
            .await;

            if t_stop.load(Ordering::Acquire) {
                break;
            }

            if let Ok(Ok((rgb, cap_ms))) = raw_cap {
                // P0-03: post-capture privacy re-check before caching or encoding
                if check_privacy_gate(
                    &cfg,
                    &agent,
                    t_allow_priv.load(Ordering::Acquire),
                    task_id,
                )
                .is_err()
                {
                    if let Ok(mut g) = t_latest.lock() {
                        g.rgb = None;
                        g.jpeg = None;
                    }
                    session.clear_cached_frame().await;
                    continue;
                }

                let diff = prev_rgb
                    .as_ref()
                    .map(|p| capture::frame_changed_ratio(p, &rgb))
                    .unwrap_or(1.0);
                let cache_empty = t_latest
                    .lock()
                    .map(|g| g.jpeg.is_none())
                    .unwrap_or(true);
                let should_push = window_switched
                    || diff >= 0.004
                    || last_pushed_at.elapsed() >= Duration::from_secs(4)
                    || cache_empty;

                if !should_push {
                    // Static screen: skip expensive JPEG encoding completely (P1-07)
                    continue;
                }

                let capture_width = cfg.capture_max_width.min(1280).max(960);
                let rgb_for_enc = rgb.clone();
                let enc_res = tokio::task::spawn_blocking(move || {
                    capture::encode_rgb_to_jpeg_bytes(&rgb_for_enc, capture_width, 76)
                        .map(|(jpg, _, _)| jpg)
                })
                .await;

                if let Ok(Ok(jpeg)) = enc_res {
                    let rt_now = agent.snapshot();
                    let priv_ok = check_privacy_gate(
                        &cfg,
                        &agent,
                        t_allow_priv.load(Ordering::Acquire),
                        task_id,
                    )
                    .is_ok();
                    if priv_ok && rt_now.pause_reason.is_none() && rt_now.pending_prompt.is_none() {
                        {
                            let mut g = t_latest.lock().unwrap();
                            g.rgb = Some(rgb.clone());
                            g.jpeg = Some(jpeg.clone());
                            g.capture_ms = cap_ms;
                        }
                        let b64 = BASE64.encode(&jpeg);
                        if session.push_frame(b64, window_switched).await.is_ok() {
                            prev_rgb = Some(rgb);
                            prev_window = window_sig;
                            last_pushed_at = Instant::now();
                        }
                    }
                }
            }

            tokio::time::sleep(Duration::from_millis(45)).await;
        }
    });

    HotStreamHandle {
        stop_flag,
        last_action_ms,
        latest_frame,
        epoch,
        task_handle: Some(task_handle),
    }
}

fn pill_hwnd_of(app: &AppHandle) -> Option<isize> {
    app.get_webview_window("pill").and_then(|w| {
        #[cfg(windows)]
        {
            w.hwnd().ok().map(|h| h.0 as isize)
        }
        #[cfg(not(windows))]
        {
            None
        }
    })
}

/// Runs the complete Dual-Channel execution loop with M3 on-demand Planner, conditional verification,
/// dual-signal high-risk confirmation, cost/step budget guardrails, and P0/P1 turn-fencing.
pub async fn run_task(
    app: AppHandle,
    task_id: u64,
    goal: String,
    cfg: AppConfig,
    mut cmd_rx: mpsc::UnboundedReceiver<RunnerCommand>,
) {
    let state = app.state::<AppState>();
    let agent = state.agent.clone();

    let monitor = match capture::resolve_monitor(&cfg.capture_monitor) {
        Ok(m) => m,
        Err(e) => {
            let rt = agent.fail_task(task_id, &format!("初始化显示器失败: {e}"));
            broadcast_runtime_state_ext(&app, &rt);
            return;
        }
    };

    let task_slug = format!(
        "{}-task-{}",
        chrono::Local::now().format("%Y%m%d-%H%M%S"),
        task_id
    );

    let mut scratchpad = String::new();
    let mut steer_history = String::new();
    let mut recent_step_summaries: Vec<String> = Vec::new();
    let mut step_num: u32 = 0;
    let mut max_steps: u32 = cfg.max_steps_per_task.max(5);
    let mut total_in_tokens: u64 = 0;
    let mut total_out_tokens: u64 = 0;
    let mut total_cost_cny: f64 = 0.0;
    let mut unknown_price_calls: u64 = 0;
    let mut privacy_touched = false;
    let allow_privacy_once = Arc::new(AtomicBool::new(false));
    let mut consecutive_malformed: u32 = 0;
    let mut consecutive_recoverable_errors: u32 = 0;
    let mut consecutive_text_nudges: u32 = 0;
    let mut reconnect_attempts: u32 = 0;

    // P0-01: Immutable turn identity tracking
    let mut turn_seq: u64 = 0;
    let mut active_turn = TurnContext::default();

    // M3 state: stagnation, completion verification, high-risk confirmation, and cost budget guard
    let mut stagnation = StagnationTracker::default();
    let mut verify_reject_count: u32 = 0;
    let mut last_action_screen_changed = false;
    let mut budget_guard = BudgetGuard::new(cfg.max_task_cost_cny, cfg.max_daily_cost_cny);
    let mut pending_budget_kind: Option<PendingBudgetKind> = None;
    let mut pending_high_risk: Option<PendingHighRisk> = None;
    let mut pending_verify_finish: Option<PendingVerifyFinish> = None;
    let mut terminal_input_buf = String::new();
    let mut last_terminal_hwnd: Option<isize> = None;
    let mut my_overlay_gen: Option<u64> = None;

    let sys_prompt = build_controller_system_prompt(&goal, &steer_history);
    let connected = match open_controller_session(&cfg, sys_prompt).await {
        Ok(c) => c,
        Err(e) => {
            let rt = agent.fail_task(task_id, &format!("连接模型失败: {e}"));
            broadcast_runtime_state_ext(&app, &rt);
            return;
        }
    };

    let mut session: Arc<dyn ModelSession> = connected.session;
    let mut events_rx = connected.events;
    let protocol_id = session.protocol_id().to_string();

    let mut trace = TraceRecorder::start(
        cfg.trace_recording_enabled,
        cfg.max_stored_traces,
        task_slug,
        goal.clone(),
        cfg.controller_provider.clone(),
        cfg.controller_model.clone(),
        protocol_id.clone(),
        if cfg.planner_enabled {
            Some(cfg.planner_model.clone())
        } else {
            None
        },
        monitor.width.max(1) as u32,
        monitor.height.max(1) as u32,
    );

    let init_dir = OverlayDirective {
        active: true,
        cursor_x: None,
        cursor_y: None,
        cursor_trail: None,
        click_ripple: false,
        highlight_box: None,
        subtitle: Some(format!("已连接 {}，正在观察桌面…", cfg.controller_model)),
        cursor_color: cfg.cursor_color.clone(),
        show_edge_glow: cfg.show_edge_glow,
        show_subtitles: cfg.show_subtitles,
        opacity: cfg.overlay_opacity,
    };
    if let Ok((_, gen)) = show_overlay_ext(&app, &cfg, &init_dir) {
        my_overlay_gen = Some(gen);
    }

    let (priv_tx, mut priv_rx) = mpsc::unbounded_channel::<String>();
    let mut hot_stream = spawn_hot_stream(
        session.clone(),
        cfg.clone(),
        agent.clone(),
        task_id,
        priv_tx.clone(),
        allow_privacy_once.clone(),
    );

    let mut turn_started = Instant::now();
    let mut awaiting_model: bool;
    let mut timeout_retried = false;
    let mut final_outcome = "stopped";
    let mut pending_ask_call_id: Option<String> = None;
    let mut pending_prompt_kind: Option<String> = None;
    let mut pending_prompt_id: Option<String> = None;
    let mut unanswered_call_ids: Vec<String> = Vec::new();
    let mut desync_rebuild_count: u32 = 0;

    // Allocates a fresh TurnContext bound to the current Agent revision (P0-01)
    macro_rules! alloc_turn {
        () => {{
            turn_seq = turn_seq.wrapping_add(1).max(1);
            active_turn = TurnContext {
                revision: agent.current_revision(),
                turn_id: turn_seq,
            };
            active_turn
        }};
    }

    // Flush any tool calls that arrived while paused/superseded so FC history never lacks outputs.
    macro_rules! flush_unanswered_outputs {
        () => {{
            if !unanswered_call_ids.is_empty() {
                let outputs: Vec<ToolResultPayload> = unanswered_call_ids
                    .drain(..)
                    .map(|cid| ToolResultPayload {
                        call_id: cid,
                        receipt_json: "{\"ok\":false,\"code\":\"cancelled\",\"detail\":\"该动作已被用户暂停或新指令取代，未执行\"}".to_string(),
                    })
                    .collect();
                let _ = session.deliver_tool_outputs_only(outputs).await;
            }
        }};
    }

    // Helper macro to pause immediately with a privacy prompt card and purge cached pixels (P0-03).
    macro_rules! trigger_privacy_pause {
        ($matched:expr) => {{
            let matched_str: String = $matched;
            privacy_touched = true;
            hot_stream.clear_cache();
            session.clear_cached_frame().await;
            let _ = session.interrupt().await;
            awaiting_model = false;
            let card_id = uuid::Uuid::new_v4().to_string();
            pending_prompt_kind = Some("privacy".to_string());
            pending_prompt_id = Some(card_id.clone());
            let card = UserPromptCard {
                id: card_id,
                kind: "privacy".to_string(),
                title: format!("检测到隐私窗口（{matched_str}），已停止画面共享"),
                detail: "请切离敏感窗口后点击继续，或临时放行本次任务（命中隐私的任务严禁自动学习）".to_string(),
                risk_level: "high".to_string(),
                options: vec![
                    UserPromptOption { id: "stop".to_string(), label: "停止任务".to_string(), style: "danger".to_string() },
                    UserPromptOption { id: "allow_once".to_string(), label: "本次临时允许".to_string(), style: "secondary".to_string() },
                    UserPromptOption { id: "continue".to_string(), label: "继续执行".to_string(), style: "primary".to_string() },
                ],
            };
            if let Some(rt) = agent.pause_with_prompt(task_id, "privacy", card) {
                show_pill_ext(&app, false);
                broadcast_runtime_state_ext(&app, &rt);
            }
        }};
    }

    // Helper macro to record model/planner usage and return current daily total cost.
    macro_rules! record_usage_only {
        ($provider_id:expr, $model_name:expr, $usage:expr) => {{
            let u: TokenUsage = $usage;
            total_in_tokens = total_in_tokens.saturating_add(u.input_tokens);
            total_out_tokens = total_out_tokens.saturating_add(u.output_tokens);
            let (snap, cost_opt) = telemetry::record_model_usage(
                $provider_id,
                $model_name,
                u.input_tokens,
                u.output_tokens,
            );
            match cost_opt {
                Some(c) => total_cost_cny += c,
                None => {
                    unknown_price_calls += 1;
                    tracing::debug!(
                        provider = $provider_id,
                        model = $model_name,
                        "模型单价未知，费用熔断依赖步数护栏兜底"
                    );
                }
            }
            let _ = app.emit("usage-updated", &snap);
            snap.today_cost_cny
        }};
    }

    // Helper macro to check task & daily cost guardrails and pause with budget prompt if exceeded.
    macro_rules! check_cost_budget_now {
        ($today_cost_cny:expr) => {{
            let today_cny: f64 = $today_cost_cny;
            if pending_prompt_kind.is_none() && agent.snapshot().pause_reason.is_none() {
                if let Some(exceed) = budget_guard.check_exceeded(total_cost_cny, today_cny) {
                    let _ = session.interrupt().await;
                    awaiting_model = false;
                    let card_id = uuid::Uuid::new_v4().to_string();
                    pending_prompt_kind = Some("budget".to_string());
                    pending_prompt_id = Some(card_id.clone());
                    pending_budget_kind = Some(PendingBudgetKind::Cost(exceed.clone()));
                    let (title, detail) = match &exceed {
                        BudgetExceedKind::TaskCost {
                            current_cny,
                            limit_cny,
                        } => (
                            format!("单任务费用已达上限（¥{current_cny:.3} / ¥{limit_cny:.2}）"),
                            format!(
                                "当前任务已消耗约 {} Tokens（估算 ¥{current_cny:.3}），当日累计 ¥{today_cny:.3}。是否临时提高本次上限继续？",
                                total_in_tokens + total_out_tokens
                            ),
                        ),
                        BudgetExceedKind::DailyCost {
                            current_cny,
                            limit_cny,
                        } => (
                            format!("当日累计费用已达上限（¥{current_cny:.3} / ¥{limit_cny:.2}）"),
                            format!(
                                "今日累计消耗估算 ¥{current_cny:.3}（本任务 ¥{total_cost_cny:.3}）。是否临时提高本次上限继续？"
                            ),
                        ),
                    };
                    let card = UserPromptCard {
                        id: card_id,
                        kind: "budget".to_string(),
                        title,
                        detail,
                        risk_level: "medium".to_string(),
                        options: vec![
                            UserPromptOption {
                                id: "stop".to_string(),
                                label: "停止任务".to_string(),
                                style: "secondary".to_string(),
                            },
                            UserPromptOption {
                                id: "continue".to_string(),
                                label: "继续追加（本次临时提高上限）".to_string(),
                                style: "primary".to_string(),
                            },
                        ],
                    };
                    if let Some(rt) = agent.pause_with_prompt(task_id, "budget", card) {
                        show_pill_ext(&app, false);
                        broadcast_runtime_state_ext(&app, &rt);
                    }
                }
            }
        }};
    }

    // Initial task turn: P0-03 privacy-gated capture before sending first frame!
    tokio::time::sleep(Duration::from_millis(80)).await;
    match capture_safe_jpeg_bytes(&cfg, &agent, allow_privacy_once.load(Ordering::Acquire), task_id).await {
        Ok(jpg) => {
            let init_b64 = BASE64.encode(&jpg);
            let _ = session.push_frame(init_b64, true).await;
            let turn = alloc_turn!();
            if let Err(e) = session
                .send_user_text(
                    format!("当前用户任务目标：{goal}\n请观察已提交的最新桌面截图，立即调用第一个工具开始执行（每次只调用一个工具）。"),
                    true,
                    turn,
                )
                .await
            {
                hot_stream.stop();
                let _ = session.close().await;
                let rt = agent.fail_task(task_id, &format!("发送首帧与任务指令失败: {e}"));
                trace.finalize("failed", 0, 0.0);
                if let Some(gen) = my_overlay_gen {
                    hide_overlay_if_gen_ext(&app, &cfg, gen);
                }
                broadcast_runtime_state_ext(&app, &rt);
                return;
            }
            turn_started = Instant::now();
            awaiting_model = true;
        }
        Err(SafeCaptureError::PrivacyBlacklist(matched)) => {
            trigger_privacy_pause!(matched);
        }
        Err(SafeCaptureError::PrivacyShield) => {
            hot_stream.clear_cache();
            session.clear_cached_frame().await;
            awaiting_model = false;
        }
        Err(SafeCaptureError::Inactive) => {
            hot_stream.stop();
            let _ = session.close().await;
            if let Some(gen) = my_overlay_gen {
                hide_overlay_if_gen_ext(&app, &cfg, gen);
            }
            return;
        }
        Err(SafeCaptureError::Failed(e)) => {
            hot_stream.stop();
            let _ = session.close().await;
            let rt = agent.fail_task(task_id, &format!("采集初始桌面画面失败: {e}"));
            trace.finalize("failed", 0, 0.0);
            if let Some(gen) = my_overlay_gen {
                hide_overlay_if_gen_ext(&app, &cfg, gen);
            }
            broadcast_runtime_state_ext(&app, &rt);
            return;
        }
    }

    'main_loop: loop {
        if !agent.is_active_task(task_id) {
            break;
        }

        let timeout_dur = if awaiting_model && agent.snapshot().pause_reason.is_none() {
            Duration::from_secs(10)
        } else {
            Duration::from_secs(3600)
        };

        tokio::select! {
            biased;

            cmd = cmd_rx.recv() => {
                match cmd {
                    Some(RunnerCommand::Stop) | None => {
                        let _ = session.interrupt().await;
                        final_outcome = "stopped";
                        break 'main_loop;
                    }
                    Some(RunnerCommand::Interrupt) => {
                        tracing::info!(task_id = task_id, "收到 Interrupt 指令（打字暂停/急停前打断），当前 pause_reason={:?}", agent.snapshot().pause_reason);
                        let _ = session.interrupt().await;
                        if agent.snapshot().privacy_shield {
                            hot_stream.clear_cache();
                            session.clear_cached_frame().await;
                        }
                        awaiting_model = false;
                    }
                    Some(RunnerCommand::Steer(steer_text)) => {
                        let _ = session.interrupt().await;
                        stagnation.reset_counters();
                        steer_history.push_str(&format!("- 用户中途补充/纠偏：{steer_text}\n"));
                        append_scratchpad(&mut scratchpad, &format!("- 用户纠偏要求：{steer_text}"));
                        pending_prompt_kind = None;
                        pending_prompt_id = None;

                        let safe_jpg = match capture_safe_jpeg_bytes(
                            &cfg,
                            &agent,
                            allow_privacy_once.load(Ordering::Acquire),
                            task_id,
                        )
                        .await
                        {
                            Ok(j) => j,
                            Err(SafeCaptureError::PrivacyBlacklist(m)) => {
                                if let Some(hr) = pending_high_risk.take() {
                                    unanswered_call_ids.push(hr.call_id);
                                }
                                if let Some(vf) = pending_verify_finish.take() {
                                    unanswered_call_ids.push(vf.call_id);
                                }
                                if let Some(cid) = pending_ask_call_id.take() {
                                    unanswered_call_ids.push(cid);
                                }
                                flush_unanswered_outputs!();
                                trigger_privacy_pause!(m);
                                continue;
                            }
                            Err(_) => {
                                awaiting_model = false;
                                continue;
                            }
                        };
                        let b64 = BASE64.encode(&safe_jpg);
                        let _ = session.push_frame(b64.clone(), true).await;
                        let turn = alloc_turn!();

                        if let Some(hr) = pending_high_risk.take() {
                            update_subtitle(&app, &cfg, "收到用户纠偏指令，已取消待确认的高危动作…");
                            flush_unanswered_outputs!();
                            let receipt = ToolReceipt {
                                ok: false,
                                code: "steered_by_user".to_string(),
                                detail: format!("用户未放行该高危操作，并改为下达新指令：{steer_text}"),
                                latency_ms: 0,
                                screen_changed: false,
                            };
                            let _ = session.send_tool_results(
                                vec![ToolResultPayload {
                                    call_id: hr.call_id,
                                    receipt_json: serde_json::to_string(&receipt).unwrap_or_default(),
                                }],
                                b64,
                                None,
                                format!("用户取消了刚才待确认的高危动作，并下达新纠偏指令：{steer_text}。请结合最新画面调整方案。"),
                                turn,
                            ).await;
                        } else if let Some(vf) = pending_verify_finish.take() {
                            flush_unanswered_outputs!();
                            let receipt = ToolReceipt {
                                ok: false,
                                code: "user_steered".to_string(),
                                detail: format!("用户对完成核验给出补充纠偏要求：{steer_text}"),
                                latency_ms: 0,
                                screen_changed: false,
                            };
                            let _ = session.send_tool_results(
                                vec![ToolResultPayload {
                                    call_id: vf.call_id,
                                    receipt_json: serde_json::to_string(&receipt).unwrap_or_default(),
                                }],
                                b64,
                                None,
                                format!("用户补充要求：{steer_text}。请基于最新画面继续执行。"),
                                turn,
                            ).await;
                        } else if let Some(call_id) = pending_ask_call_id.take() {
                            flush_unanswered_outputs!();
                            let receipt = serde_json::json!({
                                "ok": true, "code": "user_replied", "detail": format!("用户回复/纠偏：{steer_text}")
                            });
                            let _ = session.send_tool_results(
                                vec![ToolResultPayload { call_id, receipt_json: receipt.to_string() }],
                                b64,
                                None,
                                format!("用户已回答/补充要求：{steer_text}。请结合最新画面继续任务。"),
                                turn,
                            ).await;
                        } else {
                            flush_unanswered_outputs!();
                            let _ = session.send_user_text(
                                format!("用户中途纠偏指令（优先级最高）：{steer_text}\n请结合最新桌面截图立即调整后续操作。"),
                                true,
                                turn,
                            ).await;
                        }
                        turn_started = Instant::now();
                        awaiting_model = true;
                        timeout_retried = false;
                        consecutive_recoverable_errors = 0;
                        consecutive_text_nudges = 0;
                        show_pill_ext(&app, false);
                    }
                    Some(RunnerCommand::Resume) => {
                        let need_rebuild = matches!(
                            pending_prompt_kind.as_deref(),
                            Some("content_filter" | "timeout")
                        );
                        pending_prompt_kind = None;
                        pending_prompt_id = None;
                        stagnation.reset_counters();
                        if let Some(hr) = pending_high_risk.take() {
                            unanswered_call_ids.push(hr.call_id);
                        }
                        if let Some(vf) = pending_verify_finish.take() {
                            unanswered_call_ids.push(vf.call_id);
                        }
                        if let Some(cid) = pending_ask_call_id.take() {
                            unanswered_call_ids.push(cid);
                        }
                        if !need_rebuild && awaiting_model && agent.snapshot().pause_reason.is_none() {
                            tracing::info!(task_id = task_id, "忽略重复的 Resume（当前已有回合在等待模型响应）");
                            continue;
                        }
                        if need_rebuild {
                            let turn = alloc_turn!();
                            match rebuild_clean_session(&cfg, &agent, task_id, &goal, &format!("{}\n{}", steer_history, scratchpad), session.clone(), &mut hot_stream, &priv_tx, &allow_privacy_once, "用户已手动处理敏感步骤或超时，请基于最新桌面画面继续执行原任务。".to_string(), turn).await {
                                Ok((s, ev, hs)) => {
                                    session = s; events_rx = ev; hot_stream = hs;
                                    turn_started = Instant::now(); awaiting_model = true; timeout_retried = false;
                                }
                                Err(RebuildError::PrivacyBlacklist(m)) => {
                                    trigger_privacy_pause!(m);
                                }
                                Err(RebuildError::PrivacyShieldOrPaused) => {
                                    awaiting_model = false;
                                }
                                Err(RebuildError::Fatal(e)) => {
                                    let rt = agent.fail_task(task_id, &format!("重建模型会话失败: {e}"));
                                    broadcast_runtime_state_ext(&app, &rt);
                                    final_outcome = "failed";
                                    break 'main_loop;
                                }
                            }
                        } else {
                            flush_unanswered_outputs!();
                            tokio::time::sleep(Duration::from_millis(80)).await;
                            match capture_safe_jpeg_bytes(&cfg, &agent, allow_privacy_once.load(Ordering::Acquire), task_id).await {
                                Ok(jpg) => {
                                    let b64 = BASE64.encode(&jpg);
                                    let _ = session.push_frame(b64, true).await;
                                    let turn = alloc_turn!();
                                    let _ = session.send_user_text(
                                        "用户已交还控制权，请重新观察最新提交的桌面画面继续执行原任务。".to_string(),
                                        true,
                                        turn,
                                    ).await;
                                    turn_started = Instant::now();
                                    awaiting_model = true;
                                    timeout_retried = false;
                                }
                                Err(SafeCaptureError::PrivacyBlacklist(m)) => {
                                    trigger_privacy_pause!(m);
                                }
                                Err(_) => {
                                    awaiting_model = false;
                                }
                            }
                        }
                    }
                    Some(RunnerCommand::PromptResolved { id, choice }) => {
                        // P0-01: verify prompt ID matches the active pending card before acting
                        if let Some(expected_id) = pending_prompt_id.as_deref() {
                            if expected_id != id {
                                tracing::warn!(
                                    task_id = task_id,
                                    expected = %expected_id,
                                    got = %id,
                                    "忽略已过期或不匹配的 PromptResolved 事件"
                                );
                                continue;
                            }
                        }
                        pending_prompt_id = None;
                        let kind = pending_prompt_kind.take().unwrap_or_default();
                        if choice == "stop" {
                            let rt = agent.emergency_stop("用户在询问卡选择停止");
                            broadcast_runtime_state_ext(&app, &rt);
                            final_outcome = "stopped";
                            break 'main_loop;
                        }
                        match kind.as_str() {
                            "privacy" => {
                                if choice == "allow_once" {
                                    allow_privacy_once.store(true, Ordering::Release);
                                }
                                flush_unanswered_outputs!();
                                match capture_safe_jpeg_bytes(&cfg, &agent, allow_privacy_once.load(Ordering::Acquire), task_id).await {
                                    Ok(jpg) => {
                                        let b64 = BASE64.encode(&jpg);
                                        let _ = session.push_frame(b64, true).await;
                                        let turn = alloc_turn!();
                                        let _ = session.send_user_text(
                                            "隐私暂停已解除，请基于当前最新画面继续执行任务。".to_string(),
                                            true,
                                            turn,
                                        ).await;
                                        turn_started = Instant::now();
                                        awaiting_model = true;
                                        timeout_retried = false;
                                    }
                                    Err(SafeCaptureError::PrivacyBlacklist(m)) => {
                                        trigger_privacy_pause!(m);
                                    }
                                    Err(_) => {
                                        awaiting_model = false;
                                    }
                                }
                            }
                            "budget" => {
                                let resume_msg = match pending_budget_kind.take() {
                                    Some(PendingBudgetKind::Cost(exceed)) => {
                                        let new_lim = budget_guard.grant_extension(&exceed);
                                        match exceed {
                                            BudgetExceedKind::TaskCost { .. } => {
                                                format!("用户已批准临时提高单任务费用上限至 ¥{new_lim:.2}，请基于最新画面继续完成任务。")
                                            }
                                            BudgetExceedKind::DailyCost { .. } => {
                                                format!("用户已批准临时提高当日费用上限至 ¥{new_lim:.2}，请基于最新画面继续完成任务。")
                                            }
                                        }
                                    }
                                    Some(PendingBudgetKind::Steps) | None => {
                                        max_steps = max_steps.saturating_add(15);
                                        "用户已批准追加 15 步预算，请基于最新画面继续完成任务。".to_string()
                                    }
                                };
                                flush_unanswered_outputs!();
                                match capture_safe_jpeg_bytes(&cfg, &agent, allow_privacy_once.load(Ordering::Acquire), task_id).await {
                                    Ok(jpg) => {
                                        let b64 = BASE64.encode(&jpg);
                                        let _ = session.push_frame(b64, true).await;
                                        let turn = alloc_turn!();
                                        let _ = session.send_user_text(resume_msg, true, turn).await;
                                        turn_started = Instant::now();
                                        awaiting_model = true;
                                        timeout_retried = false;
                                    }
                                    Err(SafeCaptureError::PrivacyBlacklist(m)) => {
                                        trigger_privacy_pause!(m);
                                    }
                                    Err(_) => {
                                        awaiting_model = false;
                                    }
                                }
                            }
                            "confirmation" => {
                                let Some(hr) = pending_high_risk.take() else {
                                    continue;
                                };
                                if choice == "approve" {
                                    let snap_now = agent.snapshot();
                                    if !snap_now.active || snap_now.task_id != Some(task_id) || snap_now.privacy_shield {
                                        unanswered_call_ids.push(hr.call_id);
                                        flush_unanswered_outputs!();
                                        continue;
                                    }
                                    let elapsed = hr.paused_at.elapsed();
                                    let interrupted_during_prompt =
                                        agent.interruption_seq() != hr.paused_interruption_seq;
                                    if elapsed > Duration::from_secs(15) || interrupted_during_prompt {
                                        update_subtitle(&app, &cfg, "高危确认已超时或期间发生中断，正在请主控重新核实…");
                                        flush_unanswered_outputs!();
                                        let receipt = ToolReceipt {
                                            ok: false,
                                            code: "approved_but_stale".to_string(),
                                            detail: "用户已批准该高危操作，但等待确认超过 15 秒或期间发生过接管/状态变化，画面可能已改变。请基于最新画面重新核实目标后再发起该动作。".to_string(),
                                            latency_ms: 0,
                                            screen_changed: false,
                                        };
                                        match capture_safe_jpeg_bytes(&cfg, &agent, allow_privacy_once.load(Ordering::Acquire), task_id).await {
                                            Ok(jpg) => {
                                                let b64 = BASE64.encode(&jpg);
                                                let _ = session.push_frame(b64.clone(), true).await;
                                                let turn = alloc_turn!();
                                                let _ = session.send_tool_results(
                                                    vec![ToolResultPayload {
                                                        call_id: hr.call_id,
                                                        receipt_json: serde_json::to_string(&receipt).unwrap_or_default(),
                                                    }],
                                                    b64,
                                                    None,
                                                    "用户已批准，但期间画面可能已变化，请基于最新桌面截图重新确认坐标后再执行。".to_string(),
                                                    turn,
                                                ).await;
                                                turn_started = Instant::now();
                                                awaiting_model = true;
                                                timeout_retried = false;
                                            }
                                            Err(SafeCaptureError::PrivacyBlacklist(m)) => {
                                                let _ = session.deliver_tool_outputs_only(vec![ToolResultPayload {
                                                    call_id: hr.call_id,
                                                    receipt_json: serde_json::to_string(&receipt).unwrap_or_default(),
                                                }]).await;
                                                trigger_privacy_pause!(m);
                                            }
                                            Err(_) => {
                                                let _ = session.deliver_tool_outputs_only(vec![ToolResultPayload {
                                                    call_id: hr.call_id,
                                                    receipt_json: serde_json::to_string(&receipt).unwrap_or_default(),
                                                }]).await;
                                                awaiting_model = false;
                                            }
                                        }
                                    } else {
                                        // Execute the exact approved action using the CURRENT fresh post-resolve revision
                                        let fresh_rev = agent.current_revision();
                                        step_num += 1;
                                        let step_sub = format!("已放行高危操作（步骤 {step_num}）：{}", hr.action.short_label());
                                        update_subtitle(&app, &cfg, &step_sub);

                                        let (before_rgb, before_jpg, cap_ms) = hot_stream.snapshot_latest();
                                        let frame_before_name = before_jpg.as_deref().and_then(|bytes| {
                                            trace.save_keyframe(
                                                &format!("step-{step_num:03}-before.jpg"),
                                                bytes,
                                                privacy_touched || snap_now.privacy_shield,
                                            )
                                        });
                                        let motion_app = app.clone();
                                        let on_motion_start: Arc<dyn Fn(crate::platform::input::CursorTrail, bool) + Send + Sync> =
                                            Arc::new(move |trail, click_ripple| {
                                                let _ = motion_app.emit_to(
                                                    "overlay",
                                                    "overlay-pointer-start",
                                                    PointerTrailPayload { trail, click_ripple },
                                                );
                                            });

                                        let outcome = execute_primitive(
                                            &hr.action,
                                            fresh_rev,
                                            &cfg,
                                            &agent,
                                            &monitor,
                                            pill_hwnd_of(&app),
                                            before_rgb,
                                            allow_privacy_once.load(Ordering::Acquire),
                                            Some(on_motion_start),
                                        )
                                        .await;

                                        if let Some(matched) = outcome.privacy_hit {
                                            let _ = session.deliver_tool_outputs_only(vec![ToolResultPayload {
                                                call_id: hr.call_id,
                                                receipt_json: serde_json::to_string(&outcome.receipt).unwrap_or_default(),
                                            }]).await;
                                            trigger_privacy_pause!(matched);
                                            continue;
                                        }

                                        hot_stream.mark_action_burst();
                                        update_terminal_buffer(&hr.action, &mut terminal_input_buf, &mut last_terminal_hwnd);
                                        last_action_screen_changed = outcome.receipt.screen_changed;
                                        stagnation.record_step(&hr.action, outcome.receipt.screen_changed);

                                        let frame_after_name = outcome.frame_after_jpeg.as_deref().and_then(|bytes| {
                                            trace.save_keyframe(
                                                &format!("step-{step_num:03}-after.jpg"),
                                                bytes,
                                                privacy_touched || agent.snapshot().privacy_shield,
                                            )
                                        });
                                        let step_log = TaskStepLog {
                                            step: step_num,
                                            action: hr.action.short_label(),
                                            reason: format!("已放行：{}", hr.reason),
                                            latency_ms: outcome.act_ms,
                                            status: outcome.receipt.code.clone(),
                                        };
                                        if let Some(rt) = agent.record_step(task_id, step_log, step_sub) {
                                            broadcast_runtime_state_ext(&app, &rt);
                                        }
                                        let summary_line = format!(
                                            "- 步骤{}: [用户已放行] {} -> {} ({})",
                                            step_num,
                                            hr.action.short_label(),
                                            outcome.receipt.code,
                                            if outcome.receipt.screen_changed { "画面已变" } else { "画面未变" }
                                        );
                                        append_scratchpad(&mut scratchpad, &summary_line);
                                        push_recent_step(&mut recent_step_summaries, summary_line);

                                        trace.record_step(
                                            step_num,
                                            fresh_rev,
                                            hr.reason.clone(),
                                            hr.action.clone(),
                                            format!("approved_by_user:{}", outcome.guard_verdict),
                                            outcome.receipt.clone(),
                                            cap_ms,
                                            0,
                                            outcome.act_ms,
                                            frame_before_name,
                                            frame_after_name,
                                        );

                                        flush_unanswered_outputs!();
                                        let approved_payload = ToolResultPayload {
                                            call_id: hr.call_id,
                                            receipt_json: serde_json::to_string(&outcome.receipt).unwrap_or_default(),
                                        };
                                        if agent.current_revision() != fresh_rev
                                            || agent.snapshot().pause_reason.is_some()
                                            || agent.snapshot().privacy_shield
                                            || !agent.is_active_task(task_id)
                                        {
                                            let _ = session.deliver_tool_outputs_only(vec![approved_payload]).await;
                                            awaiting_model = false;
                                            continue;
                                        }
                                        let post_b64 = match outcome.frame_after_jpeg {
                                            Some(j) => BASE64.encode(&j),
                                            None => match capture_safe_jpeg_bytes(&cfg, &agent, allow_privacy_once.load(Ordering::Acquire), task_id).await {
                                                Ok(j) => BASE64.encode(&j),
                                                Err(SafeCaptureError::PrivacyBlacklist(m)) => {
                                                    let _ = session.deliver_tool_outputs_only(vec![approved_payload]).await;
                                                    trigger_privacy_pause!(m);
                                                    continue;
                                                }
                                                Err(_) => {
                                                    let _ = session.deliver_tool_outputs_only(vec![approved_payload]).await;
                                                    awaiting_model = false;
                                                    continue;
                                                }
                                            },
                                        };
                                        let _ = session.push_frame(post_b64.clone(), true).await;
                                        let turn = alloc_turn!();
                                        let note = if hr.model_note.is_empty() {
                                            "用户已批准并执行了刚才的高危操作，请结合执行后的最新桌面截图继续推进或核实结果。".to_string()
                                        } else {
                                            format!("用户已批准并执行了刚才的高危操作（原计划：{}），请结合最新桌面截图继续推进。", hr.model_note)
                                        };
                                        let _ = session.send_tool_results(
                                            vec![approved_payload],
                                            post_b64,
                                            outcome.roi_image_b64,
                                            note,
                                            turn,
                                        ).await;
                                        turn_started = Instant::now();
                                        awaiting_model = true;
                                        timeout_retried = false;
                                    }
                                } else {
                                    // User rejected high-risk action: never execute physical input
                                    update_subtitle(&app, &cfg, "用户已拒绝高危操作，请主控改用安全方案…");
                                    let receipt = ToolReceipt {
                                        ok: false,
                                        code: "rejected_by_user".to_string(),
                                        detail: "用户拒绝了该高危操作，请勿重复尝试，请换安全替代方案或询问用户".to_string(),
                                        latency_ms: 0,
                                        screen_changed: false,
                                    };
                                    trace.record_step(
                                        step_num + 1,
                                        hr.paused_revision,
                                        hr.reason.clone(),
                                        hr.action.clone(),
                                        "rejected_by_user".to_string(),
                                        receipt.clone(),
                                        0,
                                        0,
                                        0,
                                        None,
                                        None,
                                    );
                                    append_scratchpad(
                                        &mut scratchpad,
                                        &format!("- 用户拒绝高危操作：{} ({})", hr.action.short_label(), hr.hit.title),
                                    );
                                    flush_unanswered_outputs!();
                                    let payload = ToolResultPayload {
                                        call_id: hr.call_id,
                                        receipt_json: serde_json::to_string(&receipt).unwrap_or_default(),
                                    };
                                    match capture_safe_jpeg_bytes(&cfg, &agent, allow_privacy_once.load(Ordering::Acquire), task_id).await {
                                        Ok(jpg) => {
                                            let b64 = BASE64.encode(&jpg);
                                            let _ = session.push_frame(b64.clone(), true).await;
                                            let turn = alloc_turn!();
                                            let _ = session.send_tool_results(
                                                vec![payload],
                                                b64,
                                                None,
                                                "用户拒绝了该高危操作，严禁再次重复尝试同一动作；请改用安全替代方案，或调用 ask_user/finish。".to_string(),
                                                turn,
                                            ).await;
                                            turn_started = Instant::now();
                                            awaiting_model = true;
                                            timeout_retried = false;
                                        }
                                        Err(SafeCaptureError::PrivacyBlacklist(m)) => {
                                            let _ = session.deliver_tool_outputs_only(vec![payload]).await;
                                            trigger_privacy_pause!(m);
                                        }
                                        Err(_) => {
                                            let _ = session.deliver_tool_outputs_only(vec![payload]).await;
                                            awaiting_model = false;
                                        }
                                    }
                                }
                            }
                            "verify_needs_user" => {
                                let Some(vf) = pending_verify_finish.take() else {
                                    continue;
                                };
                                if choice == "confirm_complete" {
                                    let rt = agent.finish_task(task_id, "completed", &vf.summary);
                                    broadcast_runtime_state_ext(&app, &rt);
                                    final_outcome = "completed";
                                    break 'main_loop;
                                } else {
                                    verify_reject_count += 1;
                                    flush_unanswered_outputs!();
                                    let receipt = ToolReceipt {
                                        ok: false,
                                        code: "user_requested_continue".to_string(),
                                        detail: "用户确认任务尚未完成，请结合最新桌面画面继续补齐缺失步骤，禁止立刻重复调用 finish。".to_string(),
                                        latency_ms: 0,
                                        screen_changed: false,
                                    };
                                    let payload = ToolResultPayload {
                                        call_id: vf.call_id,
                                        receipt_json: serde_json::to_string(&receipt).unwrap_or_default(),
                                    };
                                    match capture_safe_jpeg_bytes(&cfg, &agent, allow_privacy_once.load(Ordering::Acquire), task_id).await {
                                        Ok(jpg) => {
                                            let b64 = BASE64.encode(&jpg);
                                            let _ = session.push_frame(b64.clone(), true).await;
                                            let turn = alloc_turn!();
                                            let _ = session.send_tool_results(
                                                vec![payload],
                                                b64,
                                                None,
                                                "用户已确认任务仍未完成，请观察最新桌面画面继续补做。".to_string(),
                                                turn,
                                            ).await;
                                            turn_started = Instant::now();
                                            awaiting_model = true;
                                            timeout_retried = false;
                                        }
                                        Err(SafeCaptureError::PrivacyBlacklist(m)) => {
                                            let _ = session.deliver_tool_outputs_only(vec![payload]).await;
                                            trigger_privacy_pause!(m);
                                        }
                                        Err(_) => {
                                            let _ = session.deliver_tool_outputs_only(vec![payload]).await;
                                            awaiting_model = false;
                                        }
                                    }
                                }
                            }
                            "content_filter" | "timeout" => {
                                // P0-05: timeout prompt rebuilds a clean session and resets timeout_retried
                                let note = if kind == "timeout" {
                                    format!("原任务目标：{goal}。连接已重置恢复，请基于最新桌面画面与已完成进度继续执行。")
                                } else {
                                    "用户已手动处理敏感步骤，请基于最新桌面画面继续执行任务。".to_string()
                                };
                                let turn = alloc_turn!();
                                match rebuild_clean_session(&cfg, &agent, task_id, &goal, &format!("{}\n{}", steer_history, scratchpad), session.clone(), &mut hot_stream, &priv_tx, &allow_privacy_once, note, turn).await {
                                    Ok((s, ev, hs)) => {
                                        session = s; events_rx = ev; hot_stream = hs;
                                        turn_started = Instant::now(); awaiting_model = true; timeout_retried = false;
                                    }
                                    Err(RebuildError::PrivacyBlacklist(m)) => {
                                        trigger_privacy_pause!(m);
                                    }
                                    Err(RebuildError::PrivacyShieldOrPaused) => {
                                        awaiting_model = false;
                                    }
                                    Err(RebuildError::Fatal(e)) => {
                                        let rt = agent.fail_task(task_id, &format!("重建模型会话失败: {e}"));
                                        broadcast_runtime_state_ext(&app, &rt);
                                        final_outcome = "failed";
                                        break 'main_loop;
                                    }
                                }
                            }
                            "manual_pause" => {
                                flush_unanswered_outputs!();
                                tokio::time::sleep(Duration::from_millis(80)).await;
                                match capture_safe_jpeg_bytes(&cfg, &agent, allow_privacy_once.load(Ordering::Acquire), task_id).await {
                                    Ok(jpg) => {
                                        let b64 = BASE64.encode(&jpg);
                                        let _ = session.push_frame(b64, true).await;
                                        let turn = alloc_turn!();
                                        let _ = session.send_user_text(
                                            "继续执行原任务：请观察最新桌面画面，调用下一个工具。".to_string(),
                                            true,
                                            turn,
                                        ).await;
                                        turn_started = Instant::now();
                                        awaiting_model = true;
                                        timeout_retried = false;
                                    }
                                    Err(SafeCaptureError::PrivacyBlacklist(m)) => {
                                        trigger_privacy_pause!(m);
                                    }
                                    Err(_) => {
                                        awaiting_model = false;
                                    }
                                }
                            }
                            "ask_user" => {
                                if let Some(call_id) = pending_ask_call_id.take() {
                                    flush_unanswered_outputs!();
                                    let receipt = serde_json::json!({
                                        "ok": true, "code": "user_replied", "detail": format!("用户选择/回复：{choice}")
                                    });
                                    let payload = ToolResultPayload {
                                        call_id,
                                        receipt_json: receipt.to_string(),
                                    };
                                    match capture_safe_jpeg_bytes(&cfg, &agent, allow_privacy_once.load(Ordering::Acquire), task_id).await {
                                        Ok(jpg) => {
                                            let b64 = BASE64.encode(&jpg);
                                            let _ = session.push_frame(b64.clone(), true).await;
                                            let turn = alloc_turn!();
                                            let _ = session.send_tool_results(
                                                vec![payload],
                                                b64,
                                                None,
                                                format!("用户已回复：{choice}。请结合最新画面继续完成任务。"),
                                                turn,
                                            ).await;
                                            turn_started = Instant::now();
                                            awaiting_model = true;
                                            timeout_retried = false;
                                        }
                                        Err(SafeCaptureError::PrivacyBlacklist(m)) => {
                                            let _ = session.deliver_tool_outputs_only(vec![payload]).await;
                                            trigger_privacy_pause!(m);
                                        }
                                        Err(_) => {
                                            let _ = session.deliver_tool_outputs_only(vec![payload]).await;
                                            awaiting_model = false;
                                        }
                                    }
                                }
                            }
                            _ => {}
                        }
                    }
                }
            }

            Some(matched) = priv_rx.recv() => {
                if pending_prompt_kind.as_deref() != Some("privacy") {
                    trigger_privacy_pause!(matched);
                }
            }

            ev = tokio::time::timeout(timeout_dur, events_rx.recv()) => {
                match ev {
                    Err(_elapsed) => {
                        if !awaiting_model || agent.snapshot().pause_reason.is_some() {
                            continue;
                        }
                        if !timeout_retried {
                            tracing::warn!(task_id = task_id, "模型回合 10s 无事件，关闭旧连接并重建干净会话恢复");
                            timeout_retried = true;
                            update_subtitle(&app, &cfg, "当前回合响应超时，正在重建干净会话恢复…");
                            let notes = format!("{}\n{}", steer_history, scratchpad);
                            let turn = alloc_turn!();
                            match rebuild_clean_session(&cfg, &agent, task_id, &goal, &notes, session.clone(), &mut hot_stream, &priv_tx, &allow_privacy_once, format!("原任务目标：{goal}。请基于最新桌面画面和已完成进度，立即调用一个工具继续执行。"), turn).await {
                                Ok((s, ev, hs)) => {
                                    session = s; events_rx = ev; hot_stream = hs;
                                    turn_started = Instant::now();
                                    awaiting_model = true;
                                    continue;
                                }
                                Err(RebuildError::PrivacyBlacklist(m)) => {
                                    trigger_privacy_pause!(m);
                                    continue;
                                }
                                Err(RebuildError::PrivacyShieldOrPaused) => {
                                    awaiting_model = false;
                                    continue;
                                }
                                Err(RebuildError::Fatal(e)) => {
                                    tracing::warn!(task_id = task_id, "超时后重建会话失败: {e}");
                                }
                            }
                        }
                        // P0-05: explicitly stop awaiting and bind "timeout" prompt kind & id
                        awaiting_model = false;
                        pending_prompt_kind = Some("timeout".to_string());
                        pending_prompt_id = await_pause_on_timeout(&app, &agent, task_id).await;
                    }

                    Ok(None) => {
                        if reconnect_attempts < 2 && agent.is_active_task(task_id) {
                            reconnect_attempts += 1;
                            update_subtitle(&app, &cfg, &format!("连接中断，正在自动重连（第 {reconnect_attempts} 次）…"));
                            let turn = alloc_turn!();
                            match rebuild_clean_session(&cfg, &agent, task_id, &goal, &format!("{}\n{}", steer_history, scratchpad), session.clone(), &mut hot_stream, &priv_tx, &allow_privacy_once, "连接已恢复，请基于最新提交的桌面画面和任务进度继续执行原任务。".to_string(), turn).await {
                                Ok((s, ev, hs)) => {
                                    session = s; events_rx = ev; hot_stream = hs;
                                    turn_started = Instant::now(); awaiting_model = true; timeout_retried = false;
                                }
                                Err(RebuildError::PrivacyBlacklist(m)) => {
                                    trigger_privacy_pause!(m);
                                }
                                Err(RebuildError::PrivacyShieldOrPaused) => {
                                    awaiting_model = false;
                                }
                                Err(RebuildError::Fatal(e)) => {
                                    let rt = agent.fail_task(task_id, &format!("自动重连失败: {e}"));
                                    broadcast_runtime_state_ext(&app, &rt);
                                    final_outcome = "failed";
                                    break 'main_loop;
                                }
                            }
                        } else {
                            let rt = agent.fail_task(task_id, "实时模型连接已断开，自动重连未恢复");
                            broadcast_runtime_state_ext(&app, &rt);
                            final_outcome = "failed";
                            break 'main_loop;
                        }
                    }

                    Ok(Some(SessionEvent::StreamClosed(reason))) => {
                        tracing::warn!("ModelSession stream closed: {reason}");
                        if reconnect_attempts < 2 && agent.is_active_task(task_id) {
                            reconnect_attempts += 1;
                            update_subtitle(&app, &cfg, &format!("连接断开（{reason}），正在自动重连…"));
                            let turn = alloc_turn!();
                            match rebuild_clean_session(&cfg, &agent, task_id, &goal, &format!("{}\n{}", steer_history, scratchpad), session.clone(), &mut hot_stream, &priv_tx, &allow_privacy_once, "连接已恢复，请基于最新提交的桌面画面和任务进度继续执行原任务。".to_string(), turn).await {
                                Ok((s, ev, hs)) => {
                                    session = s; events_rx = ev; hot_stream = hs;
                                    turn_started = Instant::now(); awaiting_model = true; timeout_retried = false;
                                }
                                Err(RebuildError::PrivacyBlacklist(m)) => {
                                    trigger_privacy_pause!(m);
                                }
                                Err(RebuildError::PrivacyShieldOrPaused) => {
                                    awaiting_model = false;
                                }
                                Err(RebuildError::Fatal(e)) => {
                                    let rt = agent.fail_task(task_id, &format!("连接已关闭且重连失败: {e}"));
                                    broadcast_runtime_state_ext(&app, &rt);
                                    final_outcome = "failed";
                                    break 'main_loop;
                                }
                            }
                        } else {
                            let rt = agent.fail_task(task_id, &format!("连接已关闭且重连失败: {reason}"));
                            broadcast_runtime_state_ext(&app, &rt);
                            final_outcome = "failed";
                            break 'main_loop;
                        }
                    }

                    Ok(Some(SessionEvent::RecoverableError(err_msg))) => {
                        let rt_snap = agent.snapshot();
                        if rt_snap.pause_reason.is_some() || rt_snap.privacy_shield || !rt_snap.active {
                            tracing::info!(error = %err_msg, "任务处于暂停态，忽略打断产生的服务端回报错误");
                            continue;
                        }
                        tracing::warn!("Recoverable ModelSession error (active): {err_msg}");
                        let is_desync = {
                            let m = err_msg.to_ascii_lowercase();
                            m.contains("queue overflow")
                                || m.contains("already has an active response")
                                || m.contains("committing input audio")
                                || m.contains("response.cancel 超时")
                        };
                        consecutive_recoverable_errors += 1;
                        let limit = if is_desync { 3 } else { 2 };
                        if consecutive_recoverable_errors <= limit && desync_rebuild_count < 4 {
                            desync_rebuild_count += 1;
                            update_subtitle(&app, &cfg, "正在同步模型会话状态并继续…");
                            let notes = format!("{}\n{}", steer_history, scratchpad);
                            let turn = alloc_turn!();
                            match rebuild_clean_session(&cfg, &agent, task_id, &goal, &notes, session.clone(), &mut hot_stream, &priv_tx, &allow_privacy_once, format!("原任务目标：{goal}。请结合上述已完成步骤记录和最新桌面画面，直接执行下一步操作。"), turn).await {
                                Ok((s, ev, hs)) => {
                                    session = s; events_rx = ev; hot_stream = hs;
                                    turn_started = Instant::now(); awaiting_model = true; timeout_retried = false;
                                    continue;
                                }
                                Err(RebuildError::PrivacyBlacklist(m)) => {
                                    trigger_privacy_pause!(m);
                                    continue;
                                }
                                Err(RebuildError::PrivacyShieldOrPaused) => {
                                    awaiting_model = false;
                                    continue;
                                }
                                Err(RebuildError::Fatal(e)) => {
                                    tracing::warn!("自动同步重建会话失败: {e}");
                                }
                            }
                        }
                        consecutive_recoverable_errors = 0;
                        desync_rebuild_count = 0;
                        awaiting_model = false;
                        let card_id = uuid::Uuid::new_v4().to_string();
                        pending_prompt_kind = Some("manual_pause".to_string());
                        pending_prompt_id = Some(card_id.clone());
                        let card = UserPromptCard {
                            id: card_id,
                            kind: "ask_user".to_string(),
                            title: "模型服务连接波动（已自动暂停保护任务）".to_string(),
                            detail: format!("{err_msg} — 点击重试继续（会保留已完成进度），或输入新指令纠偏"),
                            risk_level: "medium".to_string(),
                            options: vec![
                                UserPromptOption { id: "stop".to_string(), label: "停止任务".to_string(), style: "secondary".to_string() },
                                UserPromptOption { id: "continue".to_string(), label: "重试继续".to_string(), style: "primary".to_string() },
                            ],
                        };
                        let rt = agent.pause_with_prompt(task_id, "manual", card).unwrap_or_else(|| agent.pause_manual(task_id, &format!("模型连接波动：{err_msg}")));
                        tracing::info!(task_id = task_id, has_prompt = rt.pending_prompt.is_some(), "模型波动暂停询问卡已设置");
                        show_pill_ext(&app, false);
                        broadcast_runtime_state_ext(&app, &rt);
                    }

                    Ok(Some(SessionEvent::Subtitle(sub))) => {
                        timeout_retried = false;
                        update_subtitle(&app, &cfg, &sub);
                    }

                    Ok(Some(SessionEvent::Usage(u))) => {
                        let today_cny = record_usage_only!(
                            &cfg.controller_provider,
                            &cfg.controller_model,
                            u
                        );
                        check_cost_budget_now!(today_cny);
                    }

                    Ok(Some(SessionEvent::ContentFiltered { detail })) => {
                        let _ = session.interrupt().await;
                        awaiting_model = false;
                        let card_id = uuid::Uuid::new_v4().to_string();
                        pending_prompt_kind = Some("content_filter".to_string());
                        pending_prompt_id = Some(card_id.clone());
                        let card = UserPromptCard {
                            id: card_id,
                            kind: "content_filter".to_string(),
                            title: "云端模型触发内容安全审核".to_string(),
                            detail: format!("{detail} — 请手动跳过或处理当前页面后点继续（将重建干净会话）"),
                            risk_level: "high".to_string(),
                            options: vec![
                                UserPromptOption { id: "stop".to_string(), label: "停止任务".to_string(), style: "danger".to_string() },
                                UserPromptOption { id: "continue".to_string(), label: "已处理，继续执行".to_string(), style: "primary".to_string() },
                            ],
                        };
                        if let Some(rt) = agent.pause_with_prompt(task_id, "content_filter", card) {
                            show_pill_ext(&app, false);
                            broadcast_runtime_state_ext(&app, &rt);
                        }
                    }

                    Ok(Some(SessionEvent::MalformedAction { call_id, name, error, sibling_call_ids, turn })) => {
                        // P0-01: reject stale-turn malformed events (still reply outputs for all call_ids)
                        if is_stale_turn(turn, active_turn, agent.current_revision()) {
                            unanswered_call_ids.push(call_id);
                            unanswered_call_ids.extend(sibling_call_ids);
                            flush_unanswered_outputs!();
                            continue;
                        }
                        consecutive_malformed += 1;
                        if consecutive_malformed >= 3 {
                            awaiting_model = false;
                            unanswered_call_ids.push(call_id);
                            unanswered_call_ids.extend(sibling_call_ids);
                            flush_unanswered_outputs!();
                            let rt = agent.pause_manual(task_id, &format!("模型连续输出异常参数 ({name}: {error})"));
                            show_pill_ext(&app, false);
                            broadcast_runtime_state_ext(&app, &rt);
                        } else {
                            let receipt = ToolReceipt {
                                ok: false,
                                code: "invalid_arguments".to_string(),
                                detail: format!("参数格式校验未通过：{error}。请修正为 0~1000 归一化坐标与合法参数后重新调用。"),
                                latency_ms: 0,
                                screen_changed: false,
                            };
                            let mut payloads = vec![ToolResultPayload {
                                call_id,
                                receipt_json: serde_json::to_string(&receipt).unwrap_or_default(),
                            }];
                            // P1-02: ensure every sibling call_id in a mixed valid+malformed batch gets an output
                            for sib_id in sibling_call_ids {
                                payloads.push(ToolResultPayload {
                                    call_id: sib_id,
                                    receipt_json: "{\"ok\":false,\"code\":\"cancelled_sibling_malformed\",\"detail\":\"同批次存在非法工具参数，本调用未执行，请修正后重新发起单个工具\"}".to_string(),
                                });
                            }
                            match capture_safe_jpeg_bytes(&cfg, &agent, allow_privacy_once.load(Ordering::Acquire), task_id).await {
                                Ok(jpg) => {
                                    let b64 = BASE64.encode(&jpg);
                                    let _ = session.push_frame(b64.clone(), true).await;
                                    let next_turn = alloc_turn!();
                                    let _ = session.send_tool_results(
                                        payloads,
                                        b64,
                                        None,
                                        "上一次工具参数不合法，请修正参数并调用一个正确的工具。".to_string(),
                                        next_turn,
                                    ).await;
                                    turn_started = Instant::now();
                                    awaiting_model = true;
                                }
                                Err(SafeCaptureError::PrivacyBlacklist(m)) => {
                                    let _ = session.deliver_tool_outputs_only(payloads).await;
                                    trigger_privacy_pause!(m);
                                }
                                Err(_) => {
                                    let _ = session.deliver_tool_outputs_only(payloads).await;
                                    awaiting_model = false;
                                }
                            }
                        }
                    }

                    Ok(Some(SessionEvent::ToolCallsBatch { calls, model_note, turn })) => {
                        tracing::info!(
                            task_id = task_id,
                            count = calls.len(),
                            labels = ?calls.iter().map(|c| c.action.short_label()).collect::<Vec<_>>(),
                            turn_rev = turn.revision,
                            turn_id = turn.turn_id,
                            curr_rev = agent.current_revision(),
                            active_turn_id = active_turn.turn_id,
                            pause = ?agent.snapshot().pause_reason,
                            "收到模型工具调用批次"
                        );

                        // P0-01: HARD TURN-IDENTITY FENCE — late events from superseded turns NEVER adopt the new Revision!
                        if is_stale_turn(turn, active_turn, agent.current_revision()) {
                            tracing::warn!(
                                task_id = task_id,
                                event_rev = turn.revision,
                                event_turn = turn.turn_id,
                                curr_rev = agent.current_revision(),
                                active_turn = active_turn.turn_id,
                                "拦截过期模型回合的 ToolCallsBatch，补取消回执并丢弃，零物理执行"
                            );
                            for c in calls {
                                unanswered_call_ids.push(c.call_id);
                            }
                            flush_unanswered_outputs!();
                            continue;
                        }

                        consecutive_malformed = 0;
                        consecutive_recoverable_errors = 0;
                        consecutive_text_nudges = 0;
                        timeout_retried = false;
                        reconnect_attempts = 0;
                        let model_ms = turn_started.elapsed().as_millis() as u64;

                        let snap = agent.snapshot();
                        if !snap.active || snap.task_id != Some(task_id) {
                            break 'main_loop;
                        }
                        if snap.pause_reason.is_some() || snap.privacy_shield {
                            for c in &calls {
                                unanswered_call_ids.push(c.call_id.clone());
                            }
                            flush_unanswered_outputs!();
                            awaiting_model = false;
                            continue;
                        }

                        if step_num >= max_steps {
                            for c in &calls {
                                unanswered_call_ids.push(c.call_id.clone());
                            }
                            flush_unanswered_outputs!();
                            let _ = session.interrupt().await;
                            awaiting_model = false;
                            let card_id = uuid::Uuid::new_v4().to_string();
                            pending_prompt_kind = Some("budget".to_string());
                            pending_prompt_id = Some(card_id.clone());
                            pending_budget_kind = Some(PendingBudgetKind::Steps);
                            let card = UserPromptCard {
                                id: card_id,
                                kind: "budget".to_string(),
                                title: format!("已达到单任务步数上限（{step_num} 步）"),
                                detail: format!(
                                    "当前累计约 {} Tokens（估算 ¥{:.3}），是否追加 15 步继续执行？",
                                    total_in_tokens + total_out_tokens,
                                    total_cost_cny
                                ),
                                risk_level: "medium".to_string(),
                                options: vec![
                                    UserPromptOption { id: "stop".to_string(), label: "立即停止".to_string(), style: "secondary".to_string() },
                                    UserPromptOption { id: "continue".to_string(), label: "追加 15 步继续".to_string(), style: "primary".to_string() },
                                ],
                            };
                            if let Some(rt) = agent.pause_with_prompt(task_id, "budget", card) {
                                show_pill_ext(&app, false);
                                broadcast_runtime_state_ext(&app, &rt);
                            }
                            continue;
                        }

                        // Execute strictly single-lane (P1-08: one physical/visual action per turn;
                        // any extra speculative calls in the same batch get explicit skipped receipts)
                        let expected_rev = if turn.revision != 0 {
                            turn.revision
                        } else {
                            snap.revision
                        };
                        let mut tool_results: Vec<ToolResultPayload> = Vec::new();
                        let mut last_roi_b64: Option<String> = None;
                        let mut last_post_action_jpg: Option<Vec<u8>> = None;
                        let mut aborted_batch = false;
                        let mut stagnation_reason: Option<String> = None;
                        let mut extra_next_turn_note: Option<String> = None;
                        let mut privacy_hit_in_batch: Option<String> = None;

                        let mut calls_iter = calls.into_iter();
                        while let Some(call) = calls_iter.next() {
                            if agent.current_revision() != expected_rev || !agent.is_active_task(task_id) {
                                unanswered_call_ids.push(call.call_id);
                                for rem in calls_iter {
                                    unanswered_call_ids.push(rem.call_id);
                                }
                                aborted_batch = true;
                                break;
                            }

                            // ---- Action::Finish (with Conditional Completion Verification) ----
                            if let Action::Finish { status, summary } = &call.action {
                                let status = status.clone();
                                let summary = summary.clone();
                                let need_verify = should_verify_completion(
                                    &status,
                                    step_num,
                                    privacy_touched,
                                    last_action_screen_changed,
                                    cfg.planner_enabled,
                                    verify_reject_count,
                                );

                                if !need_verify {
                                    let hit_verify_limit = status == "completed"
                                        && cfg.planner_enabled
                                        && verify_reject_count >= MAX_VERIFY_REJECTS;
                                    let final_summary = if hit_verify_limit {
                                        format!("{summary}（已达复核次数上限，按模型当前结果结束，请核对）")
                                    } else {
                                        summary.clone()
                                    };
                                    final_outcome = if status == "blocked" { "blocked" } else { "completed" };
                                    trace.record_step(
                                        step_num + 1,
                                        expected_rev,
                                        call.reason.clone(),
                                        call.action.clone(),
                                        if hit_verify_limit { "accepted_verify_limit".to_string() } else { "allowed".to_string() },
                                        ToolReceipt {
                                            ok: true,
                                            code: final_outcome.to_string(),
                                            detail: final_summary.clone(),
                                            latency_ms: 0,
                                            screen_changed: false,
                                        },
                                        0,
                                        model_ms,
                                        0,
                                        None,
                                        None,
                                    );
                                    if !tool_results.is_empty() {
                                        let _ = session.deliver_tool_outputs_only(std::mem::take(&mut tool_results)).await;
                                    }
                                    let rt = agent.finish_task(task_id, final_outcome, &final_summary);
                                    broadcast_runtime_state_ext(&app, &rt);
                                    break 'main_loop;
                                }

                                // Conditional verification via Planner
                                if let Some(rt) = agent.set_planner_wait(task_id, Some("正在复核任务完成状态…".to_string())) {
                                    broadcast_runtime_state_ext(&app, &rt);
                                }
                                update_subtitle(&app, &cfg, "正在复核任务完成状态…");

                                let _ = run_interruptible_future(
                                    &agent,
                                    task_id,
                                    expected_rev,
                                    tokio::time::sleep(Duration::from_millis(450)),
                                )
                                .await;

                                if agent.current_revision() != expected_rev || !agent.is_active_task(task_id) {
                                    if let Some(rt) = agent.set_planner_wait(task_id, None) {
                                        broadcast_runtime_state_ext(&app, &rt);
                                    }
                                    unanswered_call_ids.push(call.call_id);
                                    for rem in calls_iter {
                                        unanswered_call_ids.push(rem.call_id);
                                    }
                                    aborted_batch = true;
                                    break;
                                }

                                // P0-03: privacy-gated screenshot for verifier
                                let fresh_jpg = match capture_safe_jpeg_bytes(
                                    &cfg,
                                    &agent,
                                    allow_privacy_once.load(Ordering::Acquire),
                                    task_id,
                                )
                                .await
                                {
                                    Ok(j) => Some(j),
                                    Err(SafeCaptureError::PrivacyBlacklist(m)) => {
                                        if let Some(rt) = agent.set_planner_wait(task_id, None) {
                                            broadcast_runtime_state_ext(&app, &rt);
                                        }
                                        unanswered_call_ids.push(call.call_id);
                                        for rem in calls_iter {
                                            unanswered_call_ids.push(rem.call_id);
                                        }
                                        privacy_hit_in_batch = Some(m);
                                        aborted_batch = true;
                                        break;
                                    }
                                    Err(SafeCaptureError::PrivacyShield | SafeCaptureError::Inactive) => {
                                        if let Some(rt) = agent.set_planner_wait(task_id, None) {
                                            broadcast_runtime_state_ext(&app, &rt);
                                        }
                                        unanswered_call_ids.push(call.call_id);
                                        for rem in calls_iter {
                                            unanswered_call_ids.push(rem.call_id);
                                        }
                                        aborted_batch = true;
                                        break;
                                    }
                                    Err(SafeCaptureError::Failed(_)) => None,
                                };
                                let fresh_b64 = fresh_jpg.as_deref().map(|j| BASE64.encode(j));
                                let pctx = build_planner_context(
                                    &goal,
                                    &steer_history,
                                    &scratchpad,
                                    &recent_step_summaries,
                                    "请核验任务是否已完成",
                                    fresh_b64,
                                );

                                let verify_outcome = run_interruptible_future(
                                    &agent,
                                    task_id,
                                    expected_rev,
                                    planner::verify_completion(&cfg, &pctx, &summary),
                                )
                                .await
                                .flatten();

                                if let Some(rt) = agent.set_planner_wait(task_id, None) {
                                    broadcast_runtime_state_ext(&app, &rt);
                                }

                                if agent.current_revision() != expected_rev || !agent.is_active_task(task_id) {
                                    unanswered_call_ids.push(call.call_id);
                                    for rem in calls_iter {
                                        unanswered_call_ids.push(rem.call_id);
                                    }
                                    aborted_batch = true;
                                    break;
                                }

                                if let Some(ref vo) = verify_outcome {
                                    if let Some(u) = vo.usage.clone() {
                                        let _ = record_usage_only!(
                                            &cfg.planner_provider,
                                            &cfg.planner_model,
                                            u
                                        );
                                    }
                                    tracing::info!(
                                        task_id = task_id,
                                        verdict = ?vo.data.verdict,
                                        latency_ms = vo.latency_ms,
                                        used_vision = vo.used_vision,
                                        reason = %vo.data.reason,
                                        "完成核验 Planner 返回结果"
                                    );
                                }

                                match decide_verify_outcome(
                                    verify_outcome.as_ref().map(|o| &o.data),
                                    verify_reject_count,
                                ) {
                                    VerifyDecision::Accept { reached_limit } => {
                                        let final_summary = if reached_limit {
                                            format!("{summary}（已达复核次数上限，按模型当前结果结束，请核对）")
                                        } else {
                                            summary.clone()
                                        };
                                        final_outcome = "completed";
                                        trace.record_step(
                                            step_num + 1,
                                            expected_rev,
                                            call.reason.clone(),
                                            call.action.clone(),
                                            "verify_completed".to_string(),
                                            ToolReceipt {
                                                ok: true,
                                                code: "completed".to_string(),
                                                detail: final_summary.clone(),
                                                latency_ms: verify_outcome.as_ref().map(|o| o.latency_ms).unwrap_or(0),
                                                screen_changed: false,
                                            },
                                            0,
                                            model_ms,
                                            0,
                                            None,
                                            None,
                                        );
                                        if !tool_results.is_empty() {
                                            let _ = session.deliver_tool_outputs_only(std::mem::take(&mut tool_results)).await;
                                        }
                                        let rt = agent.finish_task(task_id, final_outcome, &final_summary);
                                        broadcast_runtime_state_ext(&app, &rt);
                                        break 'main_loop;
                                    }
                                    VerifyDecision::RejectAndRetry {
                                        verdict_code,
                                        detail,
                                        new_reject_count,
                                    } => {
                                        verify_reject_count = new_reject_count;
                                        let receipt = ToolReceipt {
                                            ok: false,
                                            code: verdict_code.to_string(),
                                            detail: detail.clone(),
                                            latency_ms: verify_outcome.as_ref().map(|o| o.latency_ms).unwrap_or(0),
                                            screen_changed: false,
                                        };
                                        trace.record_step(
                                            step_num + 1,
                                            expected_rev,
                                            call.reason.clone(),
                                            call.action.clone(),
                                            verdict_code.to_string(),
                                            receipt.clone(),
                                            0,
                                            model_ms,
                                            0,
                                            None,
                                            None,
                                        );
                                        append_scratchpad(
                                            &mut scratchpad,
                                            &format!("- 完成核验打回（第 {verify_reject_count}/{MAX_VERIFY_REJECTS} 次）：{detail}"),
                                        );
                                        update_subtitle(&app, &cfg, &format!("完成复核未通过（第 {verify_reject_count} 次），继续补齐…"));
                                        tool_results.push(ToolResultPayload {
                                            call_id: call.call_id,
                                            receipt_json: serde_json::to_string(&receipt).unwrap_or_default(),
                                        });
                                        last_roi_b64 = None;
                                        last_post_action_jpg = fresh_jpg;
                                        extra_next_turn_note = Some(format!(
                                            "你的 finish 声明未通过终态核验（第 {verify_reject_count}/{MAX_VERIFY_REJECTS} 次）：{detail}"
                                        ));
                                        for rem in calls_iter {
                                            tool_results.push(ToolResultPayload {
                                                call_id: rem.call_id,
                                                receipt_json: "{\"ok\":false,\"code\":\"skipped_single_action_per_turn\",\"detail\":\"本轮已执行终态核验，后续调用未执行\"}".to_string(),
                                            });
                                        }
                                        break;
                                    }
                                    VerifyDecision::AskUser { reason } => {
                                        if !tool_results.is_empty() {
                                            let _ = session.deliver_tool_outputs_only(std::mem::take(&mut tool_results)).await;
                                        }
                                        for rem in calls_iter {
                                            unanswered_call_ids.push(rem.call_id);
                                        }
                                        awaiting_model = false;
                                        let card_id = uuid::Uuid::new_v4().to_string();
                                        pending_verify_finish = Some(PendingVerifyFinish {
                                            call_id: call.call_id,
                                            summary: summary.clone(),
                                        });
                                        pending_prompt_kind = Some("verify_needs_user".to_string());
                                        pending_prompt_id = Some(card_id.clone());
                                        let card = UserPromptCard {
                                            id: card_id,
                                            kind: "ask_user".to_string(),
                                            title: "任务完成状态需要你确认".to_string(),
                                            detail: format!("核验意见：{reason}（主控总结：{summary}）"),
                                            risk_level: "info".to_string(),
                                            options: vec![
                                                UserPromptOption {
                                                    id: "confirm_complete".to_string(),
                                                    label: "已完成，结束任务".to_string(),
                                                    style: "primary".to_string(),
                                                },
                                                UserPromptOption {
                                                    id: "continue_fix".to_string(),
                                                    label: "尚未完成，继续执行".to_string(),
                                                    style: "secondary".to_string(),
                                                },
                                                UserPromptOption {
                                                    id: "stop".to_string(),
                                                    label: "停止任务".to_string(),
                                                    style: "secondary".to_string(),
                                                },
                                            ],
                                        };
                                        if let Some(rt) = agent.pause_with_prompt(task_id, "confirmation", card) {
                                            show_pill_ext(&app, false);
                                            broadcast_runtime_state_ext(&app, &rt);
                                        }
                                        aborted_batch = true;
                                        break;
                                    }
                                }
                            }

                            // ---- Action::ConsultPlanner (Controller主动咨询 Planner) ----
                            if let Action::ConsultPlanner { question } = &call.action {
                                if !cfg.planner_enabled {
                                    let receipt = ToolReceipt {
                                        ok: false,
                                        code: "planner_disabled".to_string(),
                                        detail: "按需规划模型未启用，请直接根据当前最新桌面画面自行决策并继续操作。".to_string(),
                                        latency_ms: 0,
                                        screen_changed: false,
                                    };
                                    tool_results.push(ToolResultPayload {
                                        call_id: call.call_id,
                                        receipt_json: serde_json::to_string(&receipt).unwrap_or_default(),
                                    });
                                    for rem in calls_iter {
                                        tool_results.push(ToolResultPayload {
                                            call_id: rem.call_id,
                                            receipt_json: "{\"ok\":false,\"code\":\"skipped_single_action_per_turn\",\"detail\":\"每轮仅执行一个工具，后续动作未执行\"}".to_string(),
                                        });
                                    }
                                    break;
                                }

                                if let Some(rt) = agent.set_planner_wait(task_id, Some("正在咨询规划模型…".to_string())) {
                                    broadcast_runtime_state_ext(&app, &rt);
                                }
                                update_subtitle(&app, &cfg, "正在咨询规划模型…");

                                let fresh_jpg = match capture_safe_jpeg_bytes(
                                    &cfg,
                                    &agent,
                                    allow_privacy_once.load(Ordering::Acquire),
                                    task_id,
                                )
                                .await
                                {
                                    Ok(j) => Some(j),
                                    Err(SafeCaptureError::PrivacyBlacklist(m)) => {
                                        if let Some(rt) = agent.set_planner_wait(task_id, None) {
                                            broadcast_runtime_state_ext(&app, &rt);
                                        }
                                        unanswered_call_ids.push(call.call_id);
                                        for rem in calls_iter {
                                            unanswered_call_ids.push(rem.call_id);
                                        }
                                        privacy_hit_in_batch = Some(m);
                                        aborted_batch = true;
                                        break;
                                    }
                                    Err(SafeCaptureError::PrivacyShield | SafeCaptureError::Inactive) => {
                                        if let Some(rt) = agent.set_planner_wait(task_id, None) {
                                            broadcast_runtime_state_ext(&app, &rt);
                                        }
                                        unanswered_call_ids.push(call.call_id);
                                        for rem in calls_iter {
                                            unanswered_call_ids.push(rem.call_id);
                                        }
                                        aborted_batch = true;
                                        break;
                                    }
                                    Err(SafeCaptureError::Failed(_)) => None,
                                };
                                let fresh_b64 = fresh_jpg.as_deref().map(|j| BASE64.encode(j));
                                let pctx = build_planner_context(
                                    &goal,
                                    &steer_history,
                                    &scratchpad,
                                    &recent_step_summaries,
                                    question,
                                    fresh_b64,
                                );

                                let consult_res = run_interruptible_future(
                                    &agent,
                                    task_id,
                                    expected_rev,
                                    planner::consult_planner(&cfg, &pctx),
                                )
                                .await
                                .flatten();

                                if let Some(rt) = agent.set_planner_wait(task_id, None) {
                                    broadcast_runtime_state_ext(&app, &rt);
                                }

                                if agent.current_revision() != expected_rev || !agent.is_active_task(task_id) {
                                    unanswered_call_ids.push(call.call_id);
                                    for rem in calls_iter {
                                        unanswered_call_ids.push(rem.call_id);
                                    }
                                    aborted_batch = true;
                                    break;
                                }

                                let receipt = match consult_res {
                                    Some(out) => {
                                        if let Some(u) = out.usage {
                                            let _ = record_usage_only!(
                                                &cfg.planner_provider,
                                                &cfg.planner_model,
                                                u
                                            );
                                        }
                                        let formatted = out.data.format_for_controller();
                                        let short_note: String = formatted.chars().take(180).collect();
                                        append_scratchpad(
                                            &mut scratchpad,
                                            &format!("- Planner建议：{short_note}"),
                                        );
                                        tracing::info!(
                                            task_id = task_id,
                                            latency_ms = out.latency_ms,
                                            used_vision = out.used_vision,
                                            "主控主动咨询 Planner 成功"
                                        );
                                        ToolReceipt {
                                            ok: true,
                                            code: "ok".to_string(),
                                            detail: formatted,
                                            latency_ms: out.latency_ms,
                                            screen_changed: false,
                                        }
                                    }
                                    None => ToolReceipt {
                                        ok: false,
                                        code: "planner_unavailable".to_string(),
                                        detail: "规划模型超时或暂不可用，请直接结合当前最新桌面画面自行继续决策。".to_string(),
                                        latency_ms: planner::PLANNER_HARD_TIMEOUT_SECS * 1000,
                                        screen_changed: false,
                                    },
                                };

                                trace.record_step(
                                    step_num + 1,
                                    expected_rev,
                                    call.reason.clone(),
                                    call.action.clone(),
                                    "planner_consulted".to_string(),
                                    receipt.clone(),
                                    0,
                                    model_ms,
                                    receipt.latency_ms,
                                    None,
                                    None,
                                );
                                last_roi_b64 = None;
                                last_post_action_jpg = fresh_jpg;
                                tool_results.push(ToolResultPayload {
                                    call_id: call.call_id,
                                    receipt_json: serde_json::to_string(&receipt).unwrap_or_default(),
                                });
                                for rem in calls_iter {
                                    tool_results.push(ToolResultPayload {
                                        call_id: rem.call_id,
                                        receipt_json: "{\"ok\":false,\"code\":\"skipped_single_action_per_turn\",\"detail\":\"本轮已完成规划咨询，后续动作未执行，请结合建议决定下一步\"}".to_string(),
                                    });
                                }
                                break;
                            }

                            // ---- Action::AskUser ----
                            if let Action::AskUser { question, options } = &call.action {
                                if !tool_results.is_empty() {
                                    let _ = session.deliver_tool_outputs_only(std::mem::take(&mut tool_results)).await;
                                }
                                for rem in calls_iter {
                                    unanswered_call_ids.push(rem.call_id);
                                }
                                awaiting_model = false;
                                let card_id = uuid::Uuid::new_v4().to_string();
                                pending_ask_call_id = Some(call.call_id.clone());
                                pending_prompt_kind = Some("ask_user".to_string());
                                pending_prompt_id = Some(card_id.clone());
                                let mut card_opts: Vec<UserPromptOption> = if options.is_empty() {
                                    vec![UserPromptOption { id: "已处理，请继续".to_string(), label: "已处理，继续".to_string(), style: "primary".to_string() }]
                                } else {
                                    options.iter().enumerate().map(|(i, opt)| UserPromptOption {
                                        id: opt.clone(), label: opt.clone(),
                                        style: if i == 0 { "primary" } else { "secondary" }.to_string(),
                                    }).collect()
                                };
                                card_opts.push(UserPromptOption { id: "stop".to_string(), label: "停止任务".to_string(), style: "secondary".to_string() });
                                let card = UserPromptCard {
                                    id: card_id,
                                    kind: "ask_user".to_string(),
                                    title: "LiteSkydive 需要你的协助".to_string(),
                                    detail: question.clone(),
                                    risk_level: "info".to_string(),
                                    options: card_opts,
                                };
                                if let Some(rt) = agent.pause_with_prompt(task_id, "confirmation", card) {
                                    show_pill_ext(&app, false);
                                    broadcast_runtime_state_ext(&app, &rt);
                                }
                                aborted_batch = true;
                                break;
                            }

                            // ---- Dual-Signal High-Risk Action Guard BEFORE physical execution ----
                            if matches!(
                                call.action,
                                Action::Click { .. } | Action::TypeText { .. } | Action::PressKey { .. }
                            ) {
                                let fg = uia::foreground_context();
                                if let Some(ref f) = fg {
                                    if last_terminal_hwnd != Some(f.hwnd) {
                                        terminal_input_buf.clear();
                                        last_terminal_hwnd = Some(f.hwnd);
                                    }
                                }
                                let uia_info = match &call.action {
                                    Action::Click { x, y, .. } => {
                                        let (px, py) = input::normalized_to_physical(&monitor, *x, *y);
                                        tokio::task::spawn_blocking(move || uia::element_info_at_point(px, py))
                                            .await
                                            .ok()
                                            .flatten()
                                    }
                                    _ => None,
                                };
                                if let Some(hit) = evaluate_high_risk(
                                    &call.action,
                                    &cfg,
                                    fg.as_ref(),
                                    uia_info.as_ref(),
                                    Some(terminal_input_buf.as_str()),
                                ) {
                                    tracing::info!(
                                        task_id = task_id,
                                        category = ?hit.category,
                                        action = %call.action.short_label(),
                                        title = %hit.title,
                                        "高危操作栅栏拦截，挂起等待用户确认"
                                    );
                                    if !tool_results.is_empty() {
                                        let _ = session.deliver_tool_outputs_only(std::mem::take(&mut tool_results)).await;
                                    }
                                    for rem in calls_iter {
                                        unanswered_call_ids.push(rem.call_id);
                                    }
                                    let _ = session.interrupt().await;
                                    awaiting_model = false;

                                    if let Some(gen) = show_high_risk_overlay(&app, &cfg, &monitor, &call.action, &hit) {
                                        my_overlay_gen = Some(gen);
                                    }

                                    let card_id = uuid::Uuid::new_v4().to_string();
                                    let card = UserPromptCard {
                                        id: card_id.clone(),
                                        kind: "confirmation".to_string(),
                                        title: hit.title.clone(),
                                        detail: hit.detail.clone(),
                                        risk_level: "high".to_string(),
                                        options: vec![
                                            UserPromptOption {
                                                id: "reject".to_string(),
                                                label: "拒绝".to_string(),
                                                style: "secondary".to_string(),
                                            },
                                            UserPromptOption {
                                                id: "approve".to_string(),
                                                label: "允许".to_string(),
                                                style: "primary".to_string(),
                                            },
                                        ],
                                    };
                                    if let Some(rt) = agent.pause_with_prompt(task_id, "confirmation", card) {
                                        let paused_rev = rt.revision;
                                        let paused_iseq = agent.interruption_seq();
                                        pending_prompt_kind = Some("confirmation".to_string());
                                        pending_prompt_id = Some(card_id);
                                        pending_high_risk = Some(PendingHighRisk {
                                            call_id: call.call_id,
                                            action: call.action,
                                            reason: call.reason,
                                            hit,
                                            paused_at: Instant::now(),
                                            paused_revision: paused_rev,
                                            paused_interruption_seq: paused_iseq,
                                            model_note: model_note.clone(),
                                        });
                                        show_pill_ext(&app, false);
                                        broadcast_runtime_state_ext(&app, &rt);
                                    } else {
                                        unanswered_call_ids.push(call.call_id);
                                    }
                                    aborted_batch = true;
                                    break;
                                }
                            }

                            step_num += 1;
                            let step_sub = if call.reason.is_empty() {
                                format!("步骤 {step_num}：{}", call.action.short_label())
                            } else {
                                format!("步骤 {step_num}：{}", call.reason)
                            };
                            update_subtitle(&app, &cfg, &step_sub);

                            let (before_rgb, before_jpg, cap_ms) = hot_stream.snapshot_latest();
                            let frame_before_name = before_jpg.as_deref().and_then(|bytes| {
                                trace.save_keyframe(
                                    &format!("step-{step_num:03}-before.jpg"),
                                    bytes,
                                    privacy_touched || snap.privacy_shield,
                                )
                            });

                            let motion_app = app.clone();
                            let on_motion_start: Arc<dyn Fn(crate::platform::input::CursorTrail, bool) + Send + Sync> =
                                Arc::new(move |trail, click_ripple| {
                                    let _ = motion_app.emit_to(
                                        "overlay",
                                        "overlay-pointer-start",
                                        PointerTrailPayload { trail, click_ripple },
                                    );
                                });

                            let outcome = execute_primitive(
                                &call.action,
                                expected_rev,
                                &cfg,
                                &agent,
                                &monitor,
                                pill_hwnd_of(&app),
                                before_rgb,
                                allow_privacy_once.load(Ordering::Acquire),
                                Some(on_motion_start),
                            )
                            .await;

                            if let Some(matched) = outcome.privacy_hit {
                                tool_results.push(ToolResultPayload {
                                    call_id: call.call_id,
                                    receipt_json: serde_json::to_string(&outcome.receipt).unwrap_or_default(),
                                });
                                for rem in calls_iter {
                                    unanswered_call_ids.push(rem.call_id);
                                }
                                privacy_hit_in_batch = Some(matched);
                                aborted_batch = true;
                                break;
                            }

                            hot_stream.mark_action_burst();
                            update_terminal_buffer(&call.action, &mut terminal_input_buf, &mut last_terminal_hwnd);

                            if !matches!(call.action, Action::Wait { .. } | Action::RequestZoom { .. }) {
                                last_action_screen_changed = outcome.receipt.screen_changed;
                            }
                            if let Some(stag) = stagnation.record_step(&call.action, outcome.receipt.screen_changed) {
                                stagnation_reason = Some(stag);
                            }

                            let frame_after_name = outcome.frame_after_jpeg.as_deref().and_then(|bytes| {
                                trace.save_keyframe(
                                    &format!("step-{step_num:03}-after.jpg"),
                                    bytes,
                                    privacy_touched || agent.snapshot().privacy_shield,
                                )
                            });

                            let step_log = TaskStepLog {
                                step: step_num,
                                action: call.action.short_label(),
                                reason: call.reason.clone(),
                                latency_ms: model_ms + outcome.act_ms,
                                status: outcome.receipt.code.clone(),
                            };
                            if let Some(rt) = agent.record_step(task_id, step_log, step_sub) {
                                broadcast_runtime_state_ext(&app, &rt);
                            }
                            let summary_line = format!(
                                "- 步骤{}: {} -> {} ({})",
                                step_num,
                                call.action.short_label(),
                                outcome.receipt.code,
                                if outcome.receipt.screen_changed { "画面已变" } else { "画面未变" }
                            );
                            append_scratchpad(&mut scratchpad, &summary_line);
                            push_recent_step(&mut recent_step_summaries, summary_line);

                            trace.record_step(
                                step_num,
                                expected_rev,
                                call.reason.clone(),
                                call.action.clone(),
                                outcome.guard_verdict.clone(),
                                outcome.receipt.clone(),
                                cap_ms,
                                model_ms,
                                outcome.act_ms,
                                frame_before_name,
                                frame_after_name,
                            );

                            tool_results.push(ToolResultPayload {
                                call_id: call.call_id,
                                receipt_json: serde_json::to_string(&outcome.receipt).unwrap_or_default(),
                            });

                            // P1-08: completely replace observation for this executed action (never leak stale ROI)
                            last_roi_b64 = outcome.roi_image_b64;
                            last_post_action_jpg = outcome.frame_after_jpeg;

                            // Stop if Revision changed mid-execution
                            if agent.current_revision() != expected_rev {
                                for rem in calls_iter {
                                    unanswered_call_ids.push(rem.call_id);
                                }
                                aborted_batch = true;
                                break;
                            }

                            // P1-08: strictly enforce 1 action per turn — any extra speculative calls in the same
                            // response receive an explicit skipped receipt so the model always sees fresh pixels first
                            for rem in calls_iter {
                                tool_results.push(ToolResultPayload {
                                    call_id: rem.call_id,
                                    receipt_json: "{\"ok\":false,\"code\":\"skipped_single_action_per_turn\",\"detail\":\"每轮仅执行首个工具动作以保证基于最新画面决策，后续同批次调用已跳过，请根据最新截图继续\"}".to_string(),
                                });
                            }
                            break;
                        }

                        if let Some(matched) = privacy_hit_in_batch {
                            if !tool_results.is_empty() {
                                let _ = session.deliver_tool_outputs_only(std::mem::take(&mut tool_results)).await;
                            }
                            flush_unanswered_outputs!();
                            trigger_privacy_pause!(matched);
                            continue;
                        }

                        if pending_ask_call_id.is_some()
                            || pending_high_risk.is_some()
                            || pending_verify_finish.is_some()
                            || agent.snapshot().pause_reason.is_some()
                            || agent.snapshot().privacy_shield
                        {
                            if !tool_results.is_empty() {
                                let _ = session.deliver_tool_outputs_only(std::mem::take(&mut tool_results)).await;
                            }
                            flush_unanswered_outputs!();
                            continue;
                        }

                        if aborted_batch {
                            if !tool_results.is_empty() {
                                let _ = session.deliver_tool_outputs_only(std::mem::take(&mut tool_results)).await;
                            }
                            flush_unanswered_outputs!();
                            awaiting_model = false;
                            continue;
                        }

                        // ---- Engineering-layer Stagnation Auto-Planner Rescue ----
                        let mut planner_rescue_note: Option<String> = None;
                        if let Some(stag_reason) = stagnation_reason {
                            if cfg.planner_enabled && stagnation.can_auto_invoke_planner(step_num) {
                                if let Some(rt) = agent.set_planner_wait(
                                    task_id,
                                    Some("正在咨询规划模型破局…".to_string()),
                                ) {
                                    broadcast_runtime_state_ext(&app, &rt);
                                }
                                update_subtitle(&app, &cfg, "正在咨询规划模型破局…");

                                let rescue_b64 = match &last_post_action_jpg {
                                    Some(j) => Some(BASE64.encode(j)),
                                    None => capture_safe_jpeg_bytes(
                                        &cfg,
                                        &agent,
                                        allow_privacy_once.load(Ordering::Acquire),
                                        task_id,
                                    )
                                    .await
                                    .ok()
                                    .map(|j| BASE64.encode(&j)),
                                };
                                let pctx = build_planner_context(
                                    &goal,
                                    &steer_history,
                                    &scratchpad,
                                    &recent_step_summaries,
                                    &format!("停滞自动救场：{stag_reason}"),
                                    rescue_b64,
                                );

                                let rescue_res = run_interruptible_future(
                                    &agent,
                                    task_id,
                                    expected_rev,
                                    planner::consult_planner(&cfg, &pctx),
                                )
                                .await
                                .flatten();

                                if let Some(rt) = agent.set_planner_wait(task_id, None) {
                                    broadcast_runtime_state_ext(&app, &rt);
                                }
                                stagnation.mark_auto_planner_invoked(step_num);

                                if agent.current_revision() != expected_rev || !agent.is_active_task(task_id) {
                                    if !tool_results.is_empty() {
                                        let _ = session.deliver_tool_outputs_only(std::mem::take(&mut tool_results)).await;
                                    }
                                    awaiting_model = false;
                                    continue;
                                }

                                if let Some(out) = rescue_res {
                                    if let Some(u) = out.usage {
                                        let _ = record_usage_only!(
                                            &cfg.planner_provider,
                                            &cfg.planner_model,
                                            u
                                        );
                                    }
                                    let formatted = out.data.format_for_controller();
                                    let short_note: String = formatted.chars().take(180).collect();
                                    append_scratchpad(
                                        &mut scratchpad,
                                        &format!("- 破局建议：{short_note}"),
                                    );
                                    tracing::info!(
                                        task_id = task_id,
                                        step = step_num,
                                        latency_ms = out.latency_ms,
                                        "停滞自动调用 Planner 破局成功"
                                    );
                                    planner_rescue_note = Some(format!(
                                        "【停滞自动破局建议（来自规划模型）】\n{formatted}\n请立即采纳上述策略更换操作路径，切勿重复旧坐标。"
                                    ));
                                } else {
                                    planner_rescue_note = Some(format!(
                                        "【停滞提醒】{stag_reason}。请勿继续重复同一坐标或无效动作，请尝试快捷键、滚动、局部放大或更换入口。"
                                    ));
                                }
                            } else {
                                stagnation.reset_counters();
                                planner_rescue_note = Some(format!(
                                    "【停滞提醒】{stag_reason}。请勿继续重复同一坐标或无效动作，请尝试快捷键、滚动、局部放大或更换入口。"
                                ));
                            }
                        }

                        if !tool_results.is_empty() {
                            flush_unanswered_outputs!();
                            // P1-04: Do NOT blindly drain events_rx (lifecycle events like StreamClosed/ContentFiltered must never be dropped!)
                            let post_b64 = match last_post_action_jpg {
                                Some(j) => BASE64.encode(&j),
                                None => match capture_safe_jpeg_bytes(
                                    &cfg,
                                    &agent,
                                    allow_privacy_once.load(Ordering::Acquire),
                                    task_id,
                                )
                                .await
                                {
                                    Ok(j) => BASE64.encode(&j),
                                    Err(SafeCaptureError::PrivacyBlacklist(m)) => {
                                        let _ = session.deliver_tool_outputs_only(std::mem::take(&mut tool_results)).await;
                                        trigger_privacy_pause!(m);
                                        continue;
                                    }
                                    Err(_) => {
                                        let _ = session.deliver_tool_outputs_only(std::mem::take(&mut tool_results)).await;
                                        awaiting_model = false;
                                        continue;
                                    }
                                },
                            };
                            let _ = session.push_frame(post_b64.clone(), true).await;
                            let next_turn = alloc_turn!();
                            let base_note = if let Some(en) = extra_next_turn_note {
                                en
                            } else if model_note.is_empty() {
                                "以上是上一步工具执行结果与刚执行完毕后的最新桌面截图。请严格按屏幕实际显示的数值/状态判断：若结果有误先修正重算，确认无误后再 finish；否则调用下一个工具推进。".to_string()
                            } else {
                                format!("你上一步的想法是「{model_note}」。这是执行后的最新桌面截图，请以画面中真实显示的数值为准（不要凭记忆猜结果）；若有误先修正，无误则继续或调用 finish。")
                            };
                            let note = match planner_rescue_note {
                                Some(rescue) => format!("{base_note}\n\n{rescue}"),
                                None => base_note,
                            };
                            if let Err(e) = session.send_tool_results(tool_results, post_b64, last_roi_b64, note, next_turn).await {
                                tracing::warn!("回传工具结果发送失败: {e}");
                            }
                            turn_started = Instant::now();
                            awaiting_model = true;
                            consecutive_recoverable_errors = 0;
                            desync_rebuild_count = 0;
                        } else if let Some(rescue) = planner_rescue_note {
                            let _ = session.interrupt().await;
                            flush_unanswered_outputs!();
                            match capture_safe_jpeg_bytes(&cfg, &agent, allow_privacy_once.load(Ordering::Acquire), task_id).await {
                                Ok(jpg) => {
                                    let b64 = BASE64.encode(&jpg);
                                    let _ = session.push_frame(b64, true).await;
                                    let next_turn = alloc_turn!();
                                    let _ = session.send_user_text(rescue, true, next_turn).await;
                                    turn_started = Instant::now();
                                    awaiting_model = true;
                                }
                                Err(SafeCaptureError::PrivacyBlacklist(m)) => {
                                    trigger_privacy_pause!(m);
                                }
                                Err(_) => {
                                    awaiting_model = false;
                                }
                            }
                        } else {
                            awaiting_model = false;
                        }
                    }

                    Ok(Some(SessionEvent::TurnFinished { summary, turn })) => {
                        if is_stale_turn(turn, active_turn, agent.current_revision()) {
                            tracing::debug!(
                                task_id = task_id,
                                event_turn = turn.turn_id,
                                active_turn = active_turn.turn_id,
                                "忽略过期回合的 TurnFinished 事件"
                            );
                            continue;
                        }
                        tracing::info!(task_id = task_id, summary = %summary, awaiting_model = awaiting_model, nudges = consecutive_text_nudges, "模型回合结束未调用工具");
                        if !summary.is_empty() {
                            update_subtitle(&app, &cfg, &summary);
                        }
                        if awaiting_model && agent.snapshot().pause_reason.is_none() {
                            consecutive_text_nudges += 1;
                            if consecutive_text_nudges <= 2 {
                                match capture_safe_jpeg_bytes(&cfg, &agent, allow_privacy_once.load(Ordering::Acquire), task_id).await {
                                    Ok(jpg) => {
                                        let b64 = BASE64.encode(&jpg);
                                        let _ = session.push_frame(b64, true).await;
                                        let next_turn = alloc_turn!();
                                        let _ = session.send_user_text(
                                            "请直接调用一个桌面工具函数继续执行；若任务已确认完成或客观受阻，请调用 finish 工具。".to_string(),
                                            true,
                                            next_turn,
                                        ).await;
                                        turn_started = Instant::now();
                                    }
                                    Err(SafeCaptureError::PrivacyBlacklist(m)) => {
                                        trigger_privacy_pause!(m);
                                    }
                                    Err(_) => {
                                        awaiting_model = false;
                                    }
                                }
                            } else {
                                consecutive_text_nudges = 0;
                                awaiting_model = false;
                                let card_id = uuid::Uuid::new_v4().to_string();
                                pending_prompt_kind = Some("manual_pause".to_string());
                                pending_prompt_id = Some(card_id.clone());
                                let card = UserPromptCard {
                                    id: card_id,
                                    kind: "ask_user".to_string(),
                                    title: "模型输出文本但未调用动作工具".to_string(),
                                    detail: format!("模型最近回复：{} — 你可以输入补充要求纠偏，或点继续让它重试", summary.chars().take(80).collect::<String>()),
                                    risk_level: "info".to_string(),
                                    options: vec![
                                        UserPromptOption { id: "stop".to_string(), label: "结束任务".to_string(), style: "secondary".to_string() },
                                        UserPromptOption { id: "continue".to_string(), label: "继续执行".to_string(), style: "primary".to_string() },
                                    ],
                                };
                                let rt = agent.pause_with_prompt(task_id, "manual", card).unwrap_or_else(|| agent.pause_manual(task_id, "模型未调用工具，等待确认"));
                                show_pill_ext(&app, false);
                                broadcast_runtime_state_ext(&app, &rt);
                            }
                        }
                    }

                    Ok(Some(SessionEvent::Error(err_msg))) => {
                        tracing::warn!("ModelSession fatal error: {err_msg}");
                        let rt = agent.fail_task(task_id, &format!("模型会话错误: {err_msg}"));
                        broadcast_runtime_state_ext(&app, &rt);
                        final_outcome = "failed";
                        break 'main_loop;
                    }

                    Ok(Some(SessionEvent::Reconnecting { attempt })) => {
                        update_subtitle(&app, &cfg, &format!("实时流重连中（第 {attempt} 次）…"));
                    }
                }
            }
        }
    }

    hot_stream.stop();
    let _ = session.close().await;
    // P2-02: only hide overlay if it still belongs to this task's generation
    if let Some(gen) = my_overlay_gen {
        hide_overlay_if_gen_ext(&app, &cfg, gen);
    }

    let total_tokens = total_in_tokens.saturating_add(total_out_tokens);
    trace.finalize(final_outcome, total_tokens, total_cost_cny);
    tracing::info!(
        task_id = task_id,
        final_outcome = final_outcome,
        steps = step_num,
        tokens = total_tokens,
        cost_cny = total_cost_cny,
        "任务结束"
    );

    if step_num > 0 || total_tokens > 0 {
        let snap = telemetry::record_task_summary(
            goal,
            format!("{}/{}", cfg.controller_provider, cfg.controller_model),
            step_num,
            total_in_tokens,
            total_out_tokens,
            total_cost_cny,
            unknown_price_calls,
        );
        let _ = app.emit("usage-updated", &snap);
    }

    let state = app.state::<AppState>();
    let mut slot = state.active_runner_tx.lock().unwrap();
    if let Some((tid, _)) = slot.as_ref() {
        if *tid == task_id {
            *slot = None;
        }
    }
}

/// Checks whether a server turn event belongs to a superseded Revision or Turn ID (P0-01).
fn is_stale_turn(event_turn: TurnContext, active_turn: TurnContext, current_revision: u64) -> bool {
    if event_turn.revision == 0 && event_turn.turn_id == 0 {
        return false;
    }
    event_turn.revision != current_revision || event_turn.turn_id != active_turn.turn_id
}

fn append_scratchpad(scratchpad: &mut String, line: &str) {
    scratchpad.push_str(line);
    if !line.ends_with('\n') {
        scratchpad.push('\n');
    }
    let lines: Vec<&str> = scratchpad.lines().collect();
    if lines.len() > 16 {
        *scratchpad = lines[lines.len() - 16..].join("\n") + "\n";
    }
}

fn push_recent_step(recent: &mut Vec<String>, line: String) {
    recent.push(line);
    if recent.len() > 5 {
        recent.remove(0);
    }
}

fn build_planner_context(
    goal: &str,
    steer_history: &str,
    scratchpad: &str,
    recent_steps: &[String],
    question_or_reason: &str,
    screenshot_jpeg_b64: Option<String>,
) -> PlannerContext {
    let fg = uia::foreground_context();
    PlannerContext {
        goal: goal.to_string(),
        steer_history: steer_history.to_string(),
        scratchpad: scratchpad.to_string(),
        recent_steps: recent_steps.join("\n"),
        question_or_reason: question_or_reason.to_string(),
        foreground_exe: fg.as_ref().map(|f| f.exe_name.clone()).unwrap_or_default(),
        foreground_title: fg.as_ref().map(|f| f.title.clone()).unwrap_or_default(),
        screenshot_jpeg_b64,
    }
}

fn update_terminal_buffer(
    action: &Action,
    buf: &mut String,
    last_terminal_hwnd: &mut Option<isize>,
) {
    let Some(fg) = uia::foreground_context() else {
        buf.clear();
        return;
    };
    if !crate::agent::guard::is_terminal_app(&fg) {
        buf.clear();
        *last_terminal_hwnd = Some(fg.hwnd);
        return;
    }
    if *last_terminal_hwnd != Some(fg.hwnd) {
        buf.clear();
        *last_terminal_hwnd = Some(fg.hwnd);
    }
    match action {
        Action::TypeText { text, submit } => {
            if *submit {
                buf.clear();
            } else {
                buf.push_str(text);
                if buf.len() > 512 {
                    let keep_from = buf.len().saturating_sub(256);
                    *buf = buf.chars().skip(keep_from).collect();
                }
            }
        }
        Action::PressKey { keys, .. } => {
            let is_enter = keys
                .iter()
                .any(|k| matches!(k.trim().to_ascii_lowercase().as_str(), "enter" | "return"));
            let is_ctrl_c = keys.len() == 2
                && keys
                    .iter()
                    .any(|k| matches!(k.trim().to_ascii_lowercase().as_str(), "ctrl" | "control"))
                && keys.iter().any(|k| k.trim().eq_ignore_ascii_case("c"));
            if is_enter || is_ctrl_c {
                buf.clear();
            }
        }
        _ => {}
    }
}

fn show_high_risk_overlay(
    app: &AppHandle,
    cfg: &AppConfig,
    monitor: &MonitorInfo,
    action: &Action,
    hit: &HighRiskHit,
) -> Option<u64> {
    let highlight_box = match action {
        Action::Click { x, y, .. } => {
            let (px, py) = input::normalized_to_physical(monitor, *x, *y);
            let rx = (px - monitor.x) as f64;
            let ry = (py - monitor.y) as f64;
            Some(HighlightBox {
                x: (rx - 76.0).clamp(0.0, (monitor.width - 152).max(0) as f64),
                y: (ry - 24.0).clamp(0.0, (monitor.height - 48).max(0) as f64),
                width: 152.0,
                height: 48.0,
                label: hit.target_label.clone(),
            })
        }
        _ => Some(HighlightBox {
            x: (monitor.width as f64 * 0.5 - 120.0).max(0.0),
            y: 92.0,
            width: 240.0,
            height: 46.0,
            label: hit.target_label.clone(),
        }),
    };

    let directive = OverlayDirective {
        active: true,
        cursor_x: None,
        cursor_y: None,
        cursor_trail: None,
        click_ripple: false,
        highlight_box,
        subtitle: Some(format!("高危操作已拦截：{}", hit.title)),
        cursor_color: "#e11d48".to_string(),
        show_edge_glow: cfg.show_edge_glow,
        show_subtitles: cfg.show_subtitles,
        opacity: cfg.overlay_opacity,
    };
    show_overlay_ext(app, cfg, &directive).ok().map(|(_, gen)| gen)
}

/// Runs an async future (such as an on-demand Planner HTTP call) while monitoring `agent`
/// every 80ms so stop, human takeover, or steering aborts the wait in < 100ms.
async fn run_interruptible_future<F, T>(
    agent: &Arc<AgentController>,
    task_id: u64,
    expected_rev: u64,
    fut: F,
) -> Option<T>
where
    F: Future<Output = T>,
{
    tokio::pin!(fut);
    let mut ticker = tokio::time::interval(Duration::from_millis(80));
    loop {
        tokio::select! {
            biased;
            res = &mut fut => return Some(res),
            _ = ticker.tick() => {
                if !agent.is_active_task(task_id) || agent.current_revision() != expected_rev {
                    return None;
                }
            }
        }
    }
}

enum RebuildError {
    PrivacyBlacklist(String),
    PrivacyShieldOrPaused,
    Fatal(String),
}

#[allow(clippy::too_many_arguments)]
async fn rebuild_clean_session(
    cfg: &AppConfig,
    agent: &Arc<AgentController>,
    task_id: u64,
    goal: &str,
    progress_notes: &str,
    old_session: Arc<dyn ModelSession>,
    old_hot: &mut HotStreamHandle,
    priv_tx: &mpsc::UnboundedSender<String>,
    allow_privacy_once: &Arc<AtomicBool>,
    reason_text: String,
    turn: TurnContext,
) -> Result<
    (
        Arc<dyn ModelSession>,
        mpsc::UnboundedReceiver<SessionEvent>,
        HotStreamHandle,
    ),
    RebuildError,
> {
    old_hot.stop();
    let _ = old_session.close().await;

    // P0-03: respect pause / privacy state BEFORE opening or sending frames on a rebuilt session
    let snap = agent.snapshot();
    if !snap.active || snap.task_id != Some(task_id) || snap.privacy_shield || snap.pause_reason.is_some() {
        return Err(RebuildError::PrivacyShieldOrPaused);
    }

    let fresh_jpg = match capture_safe_jpeg_bytes(
        cfg,
        agent,
        allow_privacy_once.load(Ordering::Acquire),
        task_id,
    )
    .await
    {
        Ok(j) => j,
        Err(SafeCaptureError::PrivacyBlacklist(m)) => {
            return Err(RebuildError::PrivacyBlacklist(m));
        }
        Err(SafeCaptureError::PrivacyShield | SafeCaptureError::Inactive) => {
            return Err(RebuildError::PrivacyShieldOrPaused);
        }
        Err(SafeCaptureError::Failed(e)) => {
            return Err(RebuildError::Fatal(format!("重连前采屏失败: {e}")));
        }
    };

    let fresh_prompt = build_controller_system_prompt(goal, progress_notes);
    let new_conn = open_controller_session(cfg, fresh_prompt)
        .await
        .map_err(RebuildError::Fatal)?;
    let session = new_conn.session;
    let events_rx = new_conn.events;
    let mut hot_stream = spawn_hot_stream(
        session.clone(),
        cfg.clone(),
        agent.clone(),
        task_id,
        priv_tx.clone(),
        allow_privacy_once.clone(),
    );

    let b64 = BASE64.encode(&fresh_jpg);
    if let Err(e) = session.push_frame(b64, true).await {
        // P1-06: explicitly clean up newly created hot_stream & session on failure
        hot_stream.stop();
        let _ = session.close().await;
        return Err(RebuildError::Fatal(e));
    }
    if let Err(e) = session.send_user_text(reason_text, true, turn).await {
        hot_stream.stop();
        let _ = session.close().await;
        return Err(RebuildError::Fatal(e));
    }
    Ok((session, events_rx, hot_stream))
}

async fn await_pause_on_timeout(
    app: &AppHandle,
    agent: &Arc<AgentController>,
    task_id: u64,
) -> Option<String> {
    let card_id = uuid::Uuid::new_v4().to_string();
    let card = UserPromptCard {
        id: card_id.clone(),
        kind: "ask_user".to_string(),
        title: "模型响应超时（已暂停保护任务）".to_string(),
        detail: "当前网络/模型服务连续 20 秒无响应。可点「重试继续」重新连接，或直接输入新指令纠偏。".to_string(),
        risk_level: "medium".to_string(),
        options: vec![
            UserPromptOption { id: "stop".to_string(), label: "停止任务".to_string(), style: "secondary".to_string() },
            UserPromptOption { id: "continue".to_string(), label: "重试继续".to_string(), style: "primary".to_string() },
        ],
    };
    let rt = agent.pause_with_prompt(task_id, "manual", card);
    if let Some(rt) = rt {
        show_pill_ext(app, false);
        broadcast_runtime_state_ext(app, &rt);
        Some(card_id)
    } else {
        None
    }
}

fn update_subtitle(app: &AppHandle, cfg: &AppConfig, text: &str) {
    let directive = OverlayDirective {
        active: true,
        cursor_x: None,
        cursor_y: None,
        cursor_trail: None,
        click_ripple: false,
        highlight_box: None,
        subtitle: Some(text.to_string()),
        cursor_color: cfg.cursor_color.clone(),
        show_edge_glow: cfg.show_edge_glow,
        show_subtitles: cfg.show_subtitles,
        opacity: cfg.overlay_opacity,
    };
    let _ = app.emit_to("overlay", "overlay-directive", &directive);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stale_turn_fence_rejects_old_revision_and_old_turn_id() {
        let active = TurnContext {
            revision: 12,
            turn_id: 4,
        };
        // Exact match -> allowed
        assert!(!is_stale_turn(active, active, 12));
        // Old revision arriving after steer -> REJECTED (P0-01)
        assert!(is_stale_turn(
            TurnContext {
                revision: 10,
                turn_id: 3
            },
            active,
            12
        ));
        // Same revision but older turn_id -> REJECTED
        assert!(is_stale_turn(
            TurnContext {
                revision: 12,
                turn_id: 3
            },
            active,
            12
        ));
        // Revision bumped since turn started -> REJECTED
        assert!(is_stale_turn(active, active, 13));
    }
}
