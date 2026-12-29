use base64::engine::general_purpose::STANDARD as BASE64;
use base64::Engine;
use image::RgbImage;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tauri::{AppHandle, Emitter, Manager};
use tokio::sync::mpsc;

use crate::agent::executor::{execute_primitive, match_privacy_blacklist};
use crate::agent::{
    AgentController, OverlayDirective, PointerTrailPayload, TaskStepLog, UserPromptCard,
    UserPromptOption,
};
use crate::app::{
    broadcast_runtime_state_ext, hide_overlay_ext, show_overlay_ext, show_pill_ext, AppState,
};
use crate::config::AppConfig;
use crate::model::session::{open_controller_session, ModelSession, ToolResultPayload};
use crate::model::tools::build_controller_system_prompt;
use crate::model::{Action, SessionEvent, ToolReceipt};
use crate::platform::capture;
use crate::platform::privilege;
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
}

impl HotStreamHandle {
    fn mark_action_burst(&self) {
        self.last_action_ms
            .store(self.epoch.elapsed().as_millis() as u64, Ordering::Relaxed);
    }

    fn stop(&self) {
        self.stop_flag.store(true, Ordering::Release);
    }

    fn snapshot_latest(&self) -> (Option<RgbImage>, Option<Vec<u8>>, u64) {
        let g = self.latest_frame.lock().unwrap();
        (g.rgb.clone(), g.jpeg.clone(), g.capture_ms)
    }
}

/// Spawns Channel 1 (Continuous Hot-Stream Capture) feeding frames into `session`.
/// - Dynamic FPS (`active_fps` for 1.5s after an action, `idle_fps` otherwise)
/// - Static-frame skip to save work
/// - Window-switch automatic keyframe flag
/// - Instant suspension on pause, `privacy_shield`, or foreground `privacy_blacklist` match
fn spawn_hot_stream(
    session: Arc<dyn ModelSession>,
    cfg: AppConfig,
    agent: Arc<AgentController>,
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

    tokio::spawn(async move {
        let mut prev_rgb: Option<RgbImage> = None;
        let mut prev_window: Option<(isize, String)> = None;
        let mut last_pushed = Instant::now() - Duration::from_secs(10);

        while !t_stop.load(Ordering::Acquire) {
            let rt = agent.snapshot();
            if !rt.active {
                break;
            }

            if rt.privacy_shield || rt.pause_reason.is_some() || rt.pending_prompt.is_some() {
                tokio::time::sleep(Duration::from_millis(120)).await;
                continue;
            }

            let fg = privilege::foreground_window_info();
            if let Some(ref fg_info) = fg {
                if !t_allow_priv.load(Ordering::Acquire) {
                    if let Some(matched) = match_privacy_blacklist(fg_info, &cfg.privacy_blacklist) {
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

            if !window_switched && last_pushed.elapsed() < min_interval {
                tokio::time::sleep(Duration::from_millis(50)).await;
                continue;
            }

            let selector = cfg.capture_monitor.clone();
            let capture_width = cfg.capture_max_width.min(1280).max(960);

            let cap = tokio::task::spawn_blocking(move || -> Result<(RgbImage, Vec<u8>, u64), String> {
                let raw = capture::capture_raw_frame(&selector)?;
                let (jpg, _, _) = capture::encode_rgb_to_jpeg_bytes(&raw.rgb, capture_width, 76)?;
                Ok((raw.rgb, jpg, raw.capture_ms))
            })
            .await;

            if t_stop.load(Ordering::Acquire) {
                break;
            }

            if let Ok(Ok((rgb, jpeg, cap_ms))) = cap {
                let diff = prev_rgb
                    .as_ref()
                    .map(|p| capture::frame_changed_ratio(p, &rgb))
                    .unwrap_or(1.0);
                let should_push = window_switched || diff >= 0.004 || last_pushed.elapsed() >= Duration::from_secs(4);

                {
                    let mut g = t_latest.lock().unwrap();
                    g.rgb = Some(rgb.clone());
                    g.jpeg = Some(jpeg.clone());
                    g.capture_ms = cap_ms;
                }

                if should_push {
                    let rt_now = agent.snapshot();
                    if rt_now.active && !rt_now.privacy_shield && rt_now.pause_reason.is_none() {
                        let b64 = BASE64.encode(&jpeg);
                        if session.push_frame(b64, window_switched).await.is_ok() {
                            prev_rgb = Some(rgb);
                            prev_window = window_sig;
                            last_pushed = Instant::now();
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

/// Runs the complete M2 Dual-Channel execution loop for one submitted task.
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

    let task_slug = format!("{}-task-{}", chrono::Local::now().format("%Y%m%d-%H%M%S"), task_id);

    let mut scratchpad = String::new();
    let mut steer_history = String::new();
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

    let sys_prompt = build_controller_system_prompt(&goal, &steer_history);
    let connected = match open_controller_session(&cfg, sys_prompt).await {
        Ok(c) => c,
        Err(e) => {
            let rt = agent.fail_task(task_id, &format!("连接模型失败: {e}"));
            hide_overlay_ext(&app, &cfg);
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
        if cfg.planner_enabled { Some(cfg.planner_model.clone()) } else { None },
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
    let _ = show_overlay_ext(&app, &cfg, &init_dir);

    let (priv_tx, mut priv_rx) = mpsc::unbounded_channel::<String>();
    let mut hot_stream = spawn_hot_stream(
        session.clone(),
        cfg.clone(),
        agent.clone(),
        priv_tx.clone(),
        allow_privacy_once.clone(),
    );

    let mut turn_started = Instant::now();
    let mut awaiting_model = true;
    let mut timeout_retried = false;
    let mut final_outcome = "stopped";
    let mut pending_ask_call_id: Option<String> = None;
    let mut pending_prompt_kind: Option<String> = None;
    let mut unanswered_call_ids: Vec<String> = Vec::new();
    let mut desync_rebuild_count: u32 = 0;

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

    // Initial task turn: prime hot-frame cache then send goal
    tokio::time::sleep(Duration::from_millis(120)).await;
    let init_b64 = b64_of_latest_or_capture(&hot_stream, &cfg).await;
    let _ = session.push_frame(init_b64, true).await;
    if let Err(e) = session
        .send_user_text(
            format!("当前用户任务目标：{goal}\n请观察已提交的最新桌面截图，立即调用第一个工具开始执行（每次只调用一个工具）。"),
            true,
        )
        .await
    {
        hot_stream.stop();
        let _ = session.close().await;
        let rt = agent.fail_task(task_id, &format!("发送首帧与任务指令失败: {e}"));
        trace.finalize("failed", 0, 0.0);
        hide_overlay_ext(&app, &cfg);
        broadcast_runtime_state_ext(&app, &rt);
        return;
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
                        awaiting_model = false;
                    }
                    Some(RunnerCommand::Steer(steer_text)) => {
                        let _ = session.interrupt().await;
                        steer_history.push_str(&format!("- 用户中途补充/纠偏：{steer_text}\n"));
                        scratchpad.push_str(&format!("- 用户纠偏要求：{steer_text}\n"));
                        if let Some(call_id) = pending_ask_call_id.take() {
                            pending_prompt_kind = None;
                            let receipt = serde_json::json!({
                                "ok": true, "code": "user_replied", "detail": format!("用户回复/纠偏：{steer_text}")
                            });
                            let b64 = b64_of_latest_or_capture(&hot_stream, &cfg).await;
                            let _ = session.push_frame(b64.clone(), true).await;
                            let _ = session.send_tool_results(
                                vec![ToolResultPayload { call_id, receipt_json: receipt.to_string() }],
                                b64.clone(),
                                None,
                                format!("用户已回答/补充要求：{steer_text}。请结合最新画面继续任务。"),
                            ).await;
                        } else {
                            flush_unanswered_outputs!();
                            tokio::time::sleep(Duration::from_millis(80)).await;
                            let b64 = b64_of_latest_or_capture(&hot_stream, &cfg).await;
                            let _ = session.push_frame(b64.clone(), true).await;
                            let _ = session.send_user_text(
                                format!("用户中途纠偏指令（优先级最高）：{steer_text}\n请结合最新桌面截图立即调整后续操作。"),
                                true,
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
                        let need_rebuild = pending_prompt_kind.as_deref() == Some("content_filter");
                        pending_prompt_kind = None;
                        // Guard against duplicate Resume while already executing an active turn
                        if !need_rebuild && awaiting_model && agent.snapshot().pause_reason.is_none() {
                            tracing::info!(task_id = task_id, "忽略重复的 Resume（当前已有回合在等待模型响应）");
                            continue;
                        }
                        if need_rebuild {
                            match rebuild_clean_session(&app, &cfg, &agent, &goal, &format!("{}\n{}", steer_history, scratchpad), session.clone(), &hot_stream, &priv_tx, &allow_privacy_once, "用户已手动处理敏感步骤，请基于最新桌面画面继续执行原任务。".to_string()).await {
                                Ok((s, ev, hs)) => {
                                    session = s; events_rx = ev; hot_stream = hs;
                                    turn_started = Instant::now(); awaiting_model = true; timeout_retried = false;
                                }
                                Err(e) => {
                                    let rt = agent.fail_task(task_id, &format!("重建模型会话失败: {e}"));
                                    broadcast_runtime_state_ext(&app, &rt);
                                    final_outcome = "failed";
                                    break 'main_loop;
                                }
                            }
                        } else {
                            flush_unanswered_outputs!();
                            tokio::time::sleep(Duration::from_millis(80)).await;
                            let b64 = b64_of_latest_or_capture(&hot_stream, &cfg).await;
                            let _ = session.push_frame(b64.clone(), true).await;
                            let _ = session.send_user_text(
                                "用户已交还控制权，请重新观察最新提交的桌面画面继续执行原任务。".to_string(),
                                true,
                            ).await;
                            turn_started = Instant::now();
                            awaiting_model = true;
                            timeout_retried = false;
                        }
                    }
                    Some(RunnerCommand::PromptResolved { id: _, choice }) => {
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
                                let b64 = b64_of_latest_or_capture(&hot_stream, &cfg).await;
                                let _ = session.push_frame(b64.clone(), true).await;
                                let _ = session.send_user_text(
                                    "隐私暂停已解除，请基于当前最新画面继续执行任务。".to_string(),
                                    true,
                                ).await;
                                turn_started = Instant::now();
                                awaiting_model = true;
                            }
                            "budget" => {
                                max_steps = max_steps.saturating_add(15);
                                let b64 = b64_of_latest_or_capture(&hot_stream, &cfg).await;
                                let _ = session.push_frame(b64.clone(), true).await;
                                let _ = session.send_user_text(
                                    "用户已批准追加 15 步预算，请基于最新画面继续完成任务。".to_string(),
                                    true,
                                ).await;
                                turn_started = Instant::now();
                                awaiting_model = true;
                            }
                            "content_filter" => {
                                match rebuild_clean_session(&app, &cfg, &agent, &goal, &format!("{}\n{}", steer_history, scratchpad), session.clone(), &hot_stream, &priv_tx, &allow_privacy_once, "用户已手动处理敏感步骤，请基于最新桌面画面继续执行任务。".to_string()).await {
                                    Ok((s, ev, hs)) => {
                                        session = s; events_rx = ev; hot_stream = hs;
                                        turn_started = Instant::now(); awaiting_model = true; timeout_retried = false;
                                    }
                                    Err(e) => {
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
                                let b64 = b64_of_latest_or_capture(&hot_stream, &cfg).await;
                                let _ = session.push_frame(b64.clone(), true).await;
                                let _ = session.send_user_text(
                                    "继续执行原任务：请观察最新桌面画面，调用下一个工具。".to_string(),
                                    true,
                                ).await;
                                turn_started = Instant::now();
                                awaiting_model = true;
                                timeout_retried = false;
                            }
                            "ask_user" => {
                                if let Some(call_id) = pending_ask_call_id.take() {
                                    let receipt = serde_json::json!({
                                        "ok": true, "code": "user_replied", "detail": format!("用户选择/回复：{choice}")
                                    });
                                    let b64 = b64_of_latest_or_capture(&hot_stream, &cfg).await;
                                    let _ = session.push_frame(b64.clone(), true).await;
                                    let _ = session.send_tool_results(
                                        vec![ToolResultPayload { call_id, receipt_json: receipt.to_string() }],
                                        b64.clone(),
                                        None,
                                        format!("用户已回复：{choice}。请结合最新画面继续完成任务。"),
                                    ).await;
                                    turn_started = Instant::now();
                                    awaiting_model = true;
                                    timeout_retried = false;
                                }
                            }
                            _ => {}
                        }
                    }
                }
            }

            Some(matched) = priv_rx.recv() => {
                privacy_touched = true;
                let _ = session.interrupt().await;
                awaiting_model = false;
                pending_prompt_kind = Some("privacy".to_string());
                let card = UserPromptCard {
                    id: uuid::Uuid::new_v4().to_string(),
                    kind: "privacy".to_string(),
                    title: format!("检测到隐私窗口（{matched}），已停止画面共享"),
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
                            match rebuild_clean_session(&app, &cfg, &agent, &goal, &notes, session.clone(), &hot_stream, &priv_tx, &allow_privacy_once, format!("原任务目标：{goal}。请基于最新桌面画面和已完成进度，立即调用一个工具继续执行。").to_string()).await {
                                Ok((s, ev, hs)) => {
                                    session = s; events_rx = ev; hot_stream = hs;
                                    turn_started = Instant::now();
                                    awaiting_model = true;
                                    // Keep timeout_retried=true so if this fresh session ALSO times out (10s later) we pause cleanly
                                    continue;
                                }
                                Err(e) => {
                                    tracing::warn!(task_id = task_id, "超时后重建会话失败: {e}");
                                }
                            }
                        }
                        await_pause_on_timeout(&app, &agent, task_id).await;
                    }

                    Ok(None) => {
                        if reconnect_attempts < 2 && agent.is_active_task(task_id) {
                            reconnect_attempts += 1;
                            update_subtitle(&app, &cfg, &format!("连接中断，正在自动重连（第 {reconnect_attempts} 次）…"));
                            match rebuild_clean_session(&app, &cfg, &agent, &goal, &format!("{}\n{}", steer_history, scratchpad), session.clone(), &hot_stream, &priv_tx, &allow_privacy_once, "连接已恢复，请基于最新提交的桌面画面和任务进度继续执行原任务。".to_string()).await {
                                Ok((s, ev, hs)) => {
                                    session = s; events_rx = ev; hot_stream = hs;
                                    turn_started = Instant::now(); awaiting_model = true; timeout_retried = false;
                                }
                                Err(e) => {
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
                            match rebuild_clean_session(&app, &cfg, &agent, &goal, &format!("{}\n{}", steer_history, scratchpad), session.clone(), &hot_stream, &priv_tx, &allow_privacy_once, "连接已恢复，请基于最新提交的桌面画面和任务进度继续执行原任务。".to_string()).await {
                                Ok((s, ev, hs)) => {
                                    session = s; events_rx = ev; hot_stream = hs;
                                    turn_started = Instant::now(); awaiting_model = true; timeout_retried = false;
                                }
                                Err(e) => {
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
                        // Errors arriving while user is paused are usually from cancelled turns — ignore quietly.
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
                        };
                        consecutive_recoverable_errors += 1;
                        let limit = if is_desync { 3 } else { 2 };
                        if consecutive_recoverable_errors <= limit && desync_rebuild_count < 4 {
                            desync_rebuild_count += 1;
                            update_subtitle(&app, &cfg, "正在同步模型会话状态并继续…");
                            let notes = format!("{}\n{}", steer_history, scratchpad);
                            match rebuild_clean_session(&app, &cfg, &agent, &goal, &notes, session.clone(), &hot_stream, &priv_tx, &allow_privacy_once, format!("原任务目标：{goal}。请结合上述已完成步骤记录和最新桌面画面，直接执行下一步操作。").to_string()).await {
                                Ok((s, ev, hs)) => {
                                    session = s; events_rx = ev; hot_stream = hs;
                                    turn_started = Instant::now(); awaiting_model = true; timeout_retried = false;
                                    continue;
                                }
                                Err(e) => {
                                    tracing::warn!("自动同步重建会话失败: {e}");
                                }
                            }
                        }
                        consecutive_recoverable_errors = 0;
                        desync_rebuild_count = 0;
                        awaiting_model = false;
                        pending_prompt_kind = Some("manual_pause".to_string());
                        let card = UserPromptCard {
                            id: uuid::Uuid::new_v4().to_string(),
                            kind: "ask_user".to_string(),
                            title: "模型服务连接波动（已自动暂停保护任务）".to_string(),
                            detail: format!("{err_msg} — 点击重试继续（会保留已完成进度），或输入新指令纠偏"),
                            risk_level: "medium".to_string(),
                            options: vec![
                                UserPromptOption { id: "stop".to_string(), label: "停止任务".to_string(), style: "secondary".to_string() },
                                UserPromptOption { id: "continue".to_string(), label: "重试继续".to_string(), style: "primary".to_string() },
                            ],
                        };
                        let rt = agent.pause_with_prompt(task_id, "manual", card.clone()).unwrap_or_else(|| agent.pause_manual(task_id, &format!("模型连接波动：{err_msg}")));
                        tracing::info!(task_id = task_id, has_prompt = rt.pending_prompt.is_some(), "模型波动暂停询问卡已设置");
                        show_pill_ext(&app, false);
                        broadcast_runtime_state_ext(&app, &rt);
                    }

                    Ok(Some(SessionEvent::Subtitle(sub))) => {
                        timeout_retried = false;
                        update_subtitle(&app, &cfg, &sub);
                    }

                    Ok(Some(SessionEvent::Usage(u))) => {
                        total_in_tokens = total_in_tokens.saturating_add(u.input_tokens);
                        total_out_tokens = total_out_tokens.saturating_add(u.output_tokens);
                        let (snap, cost_opt) = telemetry::record_model_usage(
                            &cfg.controller_provider,
                            &cfg.controller_model,
                            u.input_tokens,
                            u.output_tokens,
                        );
                        match cost_opt {
                            Some(c) => total_cost_cny += c,
                            None => unknown_price_calls += 1,
                        }
                        let _ = app.emit("usage-updated", &snap);
                    }

                    Ok(Some(SessionEvent::ContentFiltered { detail })) => {
                        let _ = session.interrupt().await;
                        awaiting_model = false;
                        pending_prompt_kind = Some("content_filter".to_string());
                        let card = UserPromptCard {
                            id: uuid::Uuid::new_v4().to_string(),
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

                    Ok(Some(SessionEvent::MalformedAction { call_id, name, error })) => {
                        consecutive_malformed += 1;
                        awaiting_model = true;
                        if consecutive_malformed >= 3 {
                            awaiting_model = false;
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
                            let b64 = b64_of_latest_or_capture(&hot_stream, &cfg).await;
                            let _ = session.push_frame(b64.clone(), true).await;
                            let _ = session.send_tool_results(
                                vec![ToolResultPayload {
                                    call_id,
                                    receipt_json: serde_json::to_string(&receipt).unwrap_or_default(),
                                }],
                                b64.clone(),
                                None,
                                "上一次工具参数不合法，请修正参数并调用一个正确的工具。".to_string(),
                            ).await;
                            turn_started = Instant::now();
                        }
                    }

                    Ok(Some(SessionEvent::ToolCallsBatch { calls, model_note })) => {
                        tracing::info!(
                            task_id = task_id,
                            count = calls.len(),
                            labels = ?calls.iter().map(|c| c.action.short_label()).collect::<Vec<_>>(),
                            rev = agent.current_revision(),
                            pause = ?agent.snapshot().pause_reason,
                            "收到模型工具调用批次"
                        );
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
                            // Record superseded call_ids so we reply function_call_output before next resume
                            for c in &calls {
                                unanswered_call_ids.push(c.call_id.clone());
                            }
                            awaiting_model = false;
                            continue;
                        }

                        if step_num >= max_steps {
                            let _ = session.interrupt().await;
                            awaiting_model = false;
                            pending_prompt_kind = Some("budget".to_string());
                            let card = UserPromptCard {
                                id: uuid::Uuid::new_v4().to_string(),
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

                        // Execute proposed calls serially (single-lane), collect receipts for ALL tool call_ids
                        let mut tool_results: Vec<ToolResultPayload> = Vec::new();
                        let mut last_roi_b64: Option<String> = None;
                        let mut last_post_action_jpg: Option<Vec<u8>> = None;
                        let mut aborted_batch = false;

                        for call in calls.into_iter() {
                            // Revision fence before each primitive in the batch
                            if agent.current_revision() != snap.revision || !agent.is_active_task(task_id) {
                                aborted_batch = true;
                                break;
                            }
                            if matches!(call.action, Action::Finish { .. }) {
                                // Ensure any earlier calls in this batch already get receipts; finish takes over.
                                let (status, summary) = match &call.action {
                                    Action::Finish { status, summary } => (status.clone(), summary.clone()),
                                    _ => unreachable!(),
                                };
                                final_outcome = if status == "blocked" { "blocked" } else { "completed" };
                                trace.record_step(
                                    step_num + 1,
                                    snap.revision,
                                    call.reason.clone(),
                                    call.action.clone(),
                                    "allowed".to_string(),
                                    ToolReceipt { ok: true, code: final_outcome.to_string(), detail: summary.clone(), latency_ms: 0, screen_changed: false },
                                    0, model_ms, 0, None, None,
                                );
                                // Flush earlier tool receipts if any so history stays valid
                                if !tool_results.is_empty() {
                                    let _ = session.send_tool_results(std::mem::take(&mut tool_results), b64_of_latest_or_capture(&hot_stream, &cfg).await, None, "上一步已执行。".to_string()).await;
                                }
                                let rt = agent.finish_task(task_id, final_outcome, &summary);
                                broadcast_runtime_state_ext(&app, &rt);
                                break 'main_loop;
                            }

                            if let Action::AskUser { question, options } = &call.action {
                                if !tool_results.is_empty() {
                                    let b64 = b64_of_latest_or_capture(&hot_stream, &cfg).await;
                                    let _ = session.push_frame(b64.clone(), true).await;
                                    let _ = session.send_tool_results(std::mem::take(&mut tool_results), b64_of_latest_or_capture(&hot_stream, &cfg).await, None, "上一步已执行。".to_string()).await;
                                }
                                awaiting_model = false;
                                pending_ask_call_id = Some(call.call_id.clone());
                                pending_prompt_kind = Some("ask_user".to_string());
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
                                    id: uuid::Uuid::new_v4().to_string(),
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

                            step_num += 1;
                            let expected_rev = snap.revision;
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
                                privacy_touched = true;
                                let _ = priv_tx.send(matched);
                                tool_results.push(ToolResultPayload {
                                    call_id: call.call_id,
                                    receipt_json: serde_json::to_string(&outcome.receipt).unwrap_or_default(),
                                });
                                aborted_batch = true;
                                break;
                            }

                            hot_stream.mark_action_burst();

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
                            scratchpad.push_str(&format!(
                                "- 步骤{}: {} -> {} ({})\n",
                                step_num, call.action.short_label(), outcome.receipt.code,
                                if outcome.receipt.screen_changed { "画面已变" } else { "画面未变" }
                            ));
                            let lines: Vec<&str> = scratchpad.lines().collect();
                            if lines.len() > 14 {
                                scratchpad = lines[lines.len() - 14..].join("\n") + "\n";
                            }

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
                            if outcome.roi_image_b64.is_some() {
                                last_roi_b64 = outcome.roi_image_b64;
                            }
                            if outcome.frame_after_jpeg.is_some() {
                                last_post_action_jpg = outcome.frame_after_jpeg.clone();
                            }

                            // Stop further batch actions if Revision changed mid-execution
                            if agent.current_revision() != expected_rev {
                                aborted_batch = true;
                                break;
                            }
                        }

                        if pending_ask_call_id.is_some() || agent.snapshot().pause_reason.is_some() {
                            if !tool_results.is_empty() {
                                let post_b64 = match &last_post_action_jpg {
                                    Some(j) => BASE64.encode(j),
                                    None => b64_of_latest_or_capture(&hot_stream, &cfg).await,
                                };
                                let _ = session.push_frame(post_b64.clone(), true).await;
                                let _ = session.send_tool_results(std::mem::take(&mut tool_results), post_b64, last_roi_b64, "上一步工具执行完毕（其余待用户确认后继续）。".to_string()).await;
                            }
                            continue;
                        }

                        if aborted_batch {
                            awaiting_model = false;
                            continue;
                        }

                        if !tool_results.is_empty() {
                            drain_stale_events(&mut events_rx);
                            // CRITICAL: bind the EXACT freshly captured post-action frame to this tool result
                            // (never a stale hot-stream cache frame from before the click).
                            let post_b64 = match &last_post_action_jpg {
                                Some(j) => BASE64.encode(j),
                                None => b64_of_latest_or_capture(&hot_stream, &cfg).await,
                            };
                            let _ = session.push_frame(post_b64.clone(), true).await;
                            let note = if model_note.is_empty() {
                                "以上是上一步工具执行结果与刚执行完毕后的最新桌面截图。请严格按屏幕实际显示的数值/状态判断：若结果有误先修正重算，确认无误后再 finish；否则调用下一个工具推进。".to_string()
                            } else {
                                format!("你上一步的想法是「{model_note}」。这是执行后的最新桌面截图，请以画面中真实显示的数值为准（不要凭记忆猜结果）；若有误先修正，无误则继续或调用 finish。")
                            };
                            if let Err(e) = session.send_tool_results(tool_results, post_b64, last_roi_b64, note).await {
                                tracing::warn!("回传工具结果发送失败: {e}");
                            }
                            turn_started = Instant::now();
                            awaiting_model = true;
                            consecutive_recoverable_errors = 0;
                            desync_rebuild_count = 0;
                        } else {
                            awaiting_model = false;
                        }
                    }

                    Ok(Some(SessionEvent::TurnFinished { summary })) => {
                        tracing::info!(task_id = task_id, summary = %summary, awaiting_model = awaiting_model, nudges = consecutive_text_nudges, "模型回合结束未调用工具");
                        if !summary.is_empty() {
                            update_subtitle(&app, &cfg, &summary);
                        }
                        if awaiting_model && agent.snapshot().pause_reason.is_none() {
                            consecutive_text_nudges += 1;
                            if consecutive_text_nudges <= 2 {
                                let b64 = b64_of_latest_or_capture(&hot_stream, &cfg).await;
                                let _ = session.push_frame(b64.clone(), true).await;
                                let _ = session.send_user_text(
                                    "请直接调用一个桌面工具函数继续执行；若任务已确认完成或客观受阻，请调用 finish 工具。".to_string(),
                                    true,
                                ).await;
                                turn_started = Instant::now();
                            } else {
                                consecutive_text_nudges = 0;
                                awaiting_model = false;
                                pending_prompt_kind = Some("manual_pause".to_string());
                                let card = UserPromptCard {
                                    id: uuid::Uuid::new_v4().to_string(),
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
    hide_overlay_ext(&app, &cfg);

    let total_tokens = total_in_tokens.saturating_add(total_out_tokens);
    trace.finalize(final_outcome, total_tokens, total_cost_cny);
    tracing::info!(task_id = task_id, final_outcome = final_outcome, steps = step_num, tokens = total_tokens, "任务结束");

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

async fn b64_of_latest_or_capture(hot: &HotStreamHandle, cfg: &AppConfig) -> String {
    // Always prefer a freshly captured frame so steering / resume / fallback never use stale cached pixels.
    let selector = cfg.capture_monitor.clone();
    let max_w = cfg.capture_max_width.min(1280).max(960);
    let fresh = tokio::task::spawn_blocking(move || -> Result<String, String> {
        let raw = capture::capture_raw_frame(&selector)?;
        let (jpg, _, _) = capture::encode_rgb_to_jpeg_bytes(&raw.rgb, max_w, 80)?;
        Ok(BASE64.encode(&jpg))
    })
    .await;
    if let Ok(Ok(b64)) = fresh {
        if !b64.is_empty() {
            return b64;
        }
    }
    // Fallback to hot-stream cache only if live capture failed
    let (_, cached_jpg, _) = hot.snapshot_latest();
    match cached_jpg {
        Some(jpg) => BASE64.encode(&jpg),
        None => String::new(),
    }
}

async fn rebuild_clean_session(
    app: &AppHandle,
    cfg: &AppConfig,
    agent: &Arc<AgentController>,
    goal: &str,
    progress_notes: &str,
    old_session: Arc<dyn ModelSession>,
    old_hot: &HotStreamHandle,
    priv_tx: &mpsc::UnboundedSender<String>,
    allow_privacy_once: &Arc<AtomicBool>,
    reason_text: String,
) -> Result<(Arc<dyn ModelSession>, mpsc::UnboundedReceiver<SessionEvent>, HotStreamHandle), String> {
    let _ = old_session.close().await;
    old_hot.stop();
    let fresh_prompt = build_controller_system_prompt(goal, progress_notes);
    let new_conn = open_controller_session(cfg, fresh_prompt).await?;
    let session = new_conn.session;
    let events_rx = new_conn.events;
    let hot_stream = spawn_hot_stream(
        session.clone(),
        cfg.clone(),
        agent.clone(),
        priv_tx.clone(),
        allow_privacy_once.clone(),
    );
    tokio::time::sleep(Duration::from_millis(150)).await;
    let b64 = b64_of_latest_or_capture(&hot_stream, cfg).await;
    let _ = session.push_frame(b64.clone(), true).await;
    session.send_user_text(reason_text, true).await?;
    let _ = app;
    Ok((session, events_rx, hot_stream))
}

async fn await_pause_on_timeout(app: &AppHandle, agent: &Arc<AgentController>, task_id: u64) {
    let card = UserPromptCard {
        id: uuid::Uuid::new_v4().to_string(),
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
    }
}

fn drain_stale_events(events_rx: &mut mpsc::UnboundedReceiver<SessionEvent>) {
    let mut drained = 0usize;
    while events_rx.try_recv().is_ok() {
        drained += 1;
    }
    if drained > 0 {
        tracing::info!(drained = drained, "开启新模型回合前清理了旧回合残留事件");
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
