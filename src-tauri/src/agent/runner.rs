use base64::engine::general_purpose::STANDARD as BASE64;
use base64::Engine;
use image::RgbImage;
use std::collections::{BTreeMap, HashSet};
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
    broadcast_runtime_state_ext, hide_answer_card_for_action_ext, hide_overlay_if_gen_ext,
    is_answer_card_visible_ext, persist_answer_font_color_ext, show_answer_card_ext,
    show_overlay_ext, show_pill_ext, AppState,
};
use crate::config::AppConfig;
use crate::memory;
use crate::memory::health::ExternalFailureCause;
use crate::memory::learner::{
    contains_explicit_memory_intent, handle_natural_language_memory, is_pure_nl_memory_command,
    should_run_immediate_learner, spawn_post_task_learner,
};
use crate::memory::learning_trace::{
    normalize_app_label, sanitize_action, sanitize_free_text, sanitize_step_reason, LearningTrace,
    SanitizedStep,
};
use crate::memory::recall::{
    recall_for_controller, recall_for_planner, PlannerRecallMode, PlannerRecallResult,
};
use crate::model::planner::{self, PlannerContext};
use crate::model::session::{open_controller_session, ModelSession, ToolResultPayload};
use crate::model::tools::{
    build_controller_system_prompt_full, format_runtime_model_identity,
};
use crate::model::{Action, SessionEvent, TokenUsage, ToolReceipt, TurnContext};
use crate::platform::capture::{self, MonitorInfo};
use crate::platform::hook;
use crate::platform::input;
use crate::platform::privilege;
use crate::platform::uia::{self, ElementInfo, UiaQueryOutcome};
use crate::telemetry::{self, MemoryUsageRecord};
use crate::telemetry::trace::TraceRecorder;

const MAX_PLANNER_CONSULTS_PER_TASK: u32 = 6;
const FIRST_EVENT_TIMEOUT_SECS: u64 = 10;
const TURN_HARD_DEADLINE_SECS: u64 = 16;
const HTTP_VLM_TURN_TIMEOUT_SECS: u64 = 26;

/// Protocol-aware turn timeout pair `(first_event_timeout_secs, turn_hard_deadline_secs)` (P1-05).
/// - Qwen-Omni / MiniCPM-o streaming WS keep the proven 10s first-event + 16s hard deadline.
/// - Non-streaming OpenAI HTTP VLM matches `HttpVlmSession`'s 25s request timeout with 26s.
fn protocol_turn_timeouts(protocol_id: &str) -> (u64, u64) {
    match protocol_id {
        "openai-http-vlm" => (HTTP_VLM_TURN_TIMEOUT_SECS, HTTP_VLM_TURN_TIMEOUT_SECS),
        _ => (FIRST_EVENT_TIMEOUT_SECS, TURN_HARD_DEADLINE_SECS),
    }
}

/// Control commands delivered from UI/Hooks into the live dual-channel task runner.
#[derive(Debug, Clone)]
pub enum RunnerCommand {
    Steer(String),
    Resume,
    PromptResolved {
        id: String,
        choice: String,
        /// Exact immutable revision returned by `AgentController::resolve_prompt` (P0-01).
        resolved_revision: u64,
    },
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
    /// Snapshot of external (non-LiteSkydive) physical click/key epoch to detect same-window chat/tab switches (P0-01).
    paused_external_input_epoch: u64,
    /// Snapshot of original target window & UIA element verified right before approved execution (P0-01).
    target_hwnd: Option<isize>,
    target_exe: String,
    target_title: String,
    target_uia: Option<ElementInfo>,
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

/// Single authoritative pending prompt state (P1-02): eliminates fragmented `Option` fields
/// so replacing a card (e.g. Privacy overriding HighRisk) ALWAYS settles the replaced `call_id`.
enum PendingInteraction {
    HighRisk(PendingHighRisk),
    VerifyNeedsUser(PendingVerifyFinish),
    AskUser { call_id: String },
    Privacy,
    Budget(PendingBudgetKind),
    ContentFilter,
    Timeout,
    ManualPause,
    /// Dedicated variant for Windows UIPI elevation pauses (P1-01): ONLY this variant is
    /// permitted to handle `choice == "restart_admin"`, never model-supplied `AskUser` options.
    UipiBlocked,
}

struct ActivePrompt {
    id: String,
    kind: PendingInteraction,
}

/// Extracts any unsettled `call_id` from a replaced/cancelled prompt into `unanswered_call_ids` (P1-02).
fn settle_replaced_prompt(
    old: Option<ActivePrompt>,
    unanswered_call_ids: &mut Vec<String>,
) {
    if let Some(prompt) = old {
        match prompt.kind {
            PendingInteraction::HighRisk(hr) => unanswered_call_ids.push(hr.call_id),
            PendingInteraction::VerifyNeedsUser(vf) => unanswered_call_ids.push(vf.call_id),
            PendingInteraction::AskUser { call_id } => unanswered_call_ids.push(call_id),
            _ => {}
        }
    }
}

#[derive(Debug)]
enum SafeCaptureError {
    PrivacyShield,
    PrivacyBlacklist(String),
    Inactive,
    Failed(String),
}

/// Unified privacy check before/after any screen capture or transmission (P0-03, P0-01).
/// Latches irreversible `task_privacy_touched` directly at the detection source!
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
        agent.mark_task_privacy_touched(task_id);
        return Err(SafeCaptureError::PrivacyShield);
    }
    if !allow_privacy_once {
        if let Some(fg) = privilege::foreground_window_info() {
            if let Some(matched) = match_privacy_blacklist(&fg, &cfg.privacy_blacklist) {
                agent.mark_task_privacy_touched(task_id);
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

    check_privacy_gate(cfg, agent, allow_privacy_once, task_id)?;
    Ok(jpg)
}

/// Verifies whether the desktop target captured when a high-risk prompt was shown is still
/// unchanged when the user approves (P0-01: prevents executing against a switched window/tab).
fn high_risk_target_still_matches(
    hr: &PendingHighRisk,
    current_fg: Option<&privilege::ForegroundWindowInfo>,
    current_uia: Option<&ElementInfo>,
) -> bool {
    if let Some(orig_hwnd) = hr.target_hwnd {
        let Some(fg) = current_fg else {
            return false;
        };
        if fg.hwnd != orig_hwnd {
            return false;
        }
        if !hr.target_exe.is_empty() && !fg.exe_name.eq_ignore_ascii_case(&hr.target_exe) {
            return false;
        }
        if !hr.target_title.is_empty() && fg.title != hr.target_title {
            return false;
        }
    }
    if let Some(orig_uia) = hr.target_uia.as_ref() {
        if !orig_uia.name.is_empty() || !orig_uia.automation_id.is_empty() {
            let Some(cur) = current_uia else {
                return false;
            };
            if cur.name != orig_uia.name || cur.automation_id != orig_uia.automation_id {
                return false;
            }
        }
    }
    true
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
                        agent.mark_task_privacy_touched(task_id);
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

/// Parses an EXACT color token (with zero trailing characters) into `(hex, zh_label)`.
fn parse_exact_color_token(raw: &str) -> Option<(String, String)> {
    let trimmed = raw
        .trim()
        .trim_end_matches(&['的', '色'][..])
        .trim();
    if trimmed.is_empty() {
        return None;
    }
    if trimmed.starts_with('#') {
        if let Some(hex) = crate::config::sanitize_answer_color(trimmed) {
            return Some((hex.clone(), hex));
        }
        return None;
    }
    let lower = trimmed.to_ascii_lowercase();
    let table: &[(&[&str], &str, &str)] = &[
        (&["墨黑", "默认黑", "默认色", "默认", "纯黑", "黑", "black", "ink", "default"], "#0f172a", "墨黑色"),
        (&["纯白", "白", "white"], "#ffffff", "白色"),
        (&["天蓝", "深蓝", "科技蓝", "蓝", "blue"], "#2563eb", "蓝色"),
        (&["珊瑚红", "深红", "红", "red"], "#dc2626", "红色"),
        (&["翡翠绿", "翠绿", "绿", "green"], "#16a34a", "绿色"),
        (&["琥珀黄", "琥珀", "金", "黄", "yellow", "amber", "gold"], "#d97706", "琥珀黄"),
        (&["橘", "橙", "orange"], "#ea580c", "橙色"),
        (&["紫罗兰", "紫", "purple", "violet"], "#7c3aed", "紫色"),
        (&["玫瑰红", "粉", "pink", "rose"], "#db2777", "粉色"),
        (&["蓝绿", "青", "cyan", "teal"], "#0891b2", "青色"),
        (&["灰", "gray", "grey", "slate"], "#475569", "灰色"),
    ];
    for (keys, hex, label) in table {
        if keys.iter().any(|k| lower == *k) {
            return Some(((*hex).to_string(), (*label).to_string()));
        }
    }
    None
}

/// Strictly matches ONLY complete, bounded short phrases requesting a font-color change on
/// LiteSkydive's Answer Card (P1-A / P1-04). Strips ONLY outer boundary quotes/brackets/paste
/// punctuation (never deleting inner characters or relaxing grammar), rejecting any extra target
/// objects ("第一行", "第二页", "当前", "选中的", "WPS 里的") or compound actions ("再加粗", "并保存").
fn parse_pure_answer_color_command(input: &str, answer_visible: bool) -> Option<(String, String)> {
    const BOUNDARY_PUNCT: &[char] = &[
        '「', '」', '『', '』', '“', '”', '‘', '’', '"', '\'', '《', '》', '【', '】', '（', '）',
        '(', ')', '[', ']', '`', '。', '！', '!', '.', '，', ',', '：', ':', '；', ';', ' ',
    ];
    let mut s = input.trim().trim_matches(BOUNDARY_PUNCT).trim();
    if s.is_empty() || s.chars().count() > 24 || s.contains('?') || s.contains('？') {
        return None;
    }

    // Strip optional short polite prefixes (at most 2 passes)
    let polite_prefixes = ["请帮我", "麻烦帮我", "请把", "帮我把", "麻烦把", "帮我", "麻烦", "请", "把", "将"];
    for _ in 0..2 {
        let mut stripped = false;
        for p in polite_prefixes {
            if let Some(rest) = s.strip_prefix(p) {
                s = rest.trim();
                stripped = true;
                break;
            }
        }
        if !stripped {
            break;
        }
    }

    let explicit_subjects = [
        "回答框的字体颜色",
        "回答框字体颜色",
        "回答框文字颜色",
        "回答框的字体",
        "回答框字体",
        "回答框字色",
        "回答框颜色",
        "回答框的字",
        "显示框字体颜色",
        "显示框的字体",
        "显示框字体",
        "回答字体的颜色",
        "回答字体颜色",
        "回答的字体颜色",
        "回答的字体",
        "回答字体",
        "回答颜色",
        "回答的字",
    ];
    let generic_subjects = [
        "字体的颜色",
        "字体颜色",
        "文字颜色",
        "字颜色",
        "字体",
        "字色",
        "字",
        "颜色",
    ];
    let verbs = [
        "切换成", "切换为", "修改为", "修改成", "更改为", "更改成", "恢复为", "恢复成",
        "改成", "改为", "改回", "换成", "换为", "换回", "变成", "变为", "设为", "设成",
        "调成", "调为", "修改", "更改", "调整", "恢复", "改", "换", "变", "用",
    ];
    let preps = ["为", "成", "到"];

    fn match_subject<'a>(
        text: &'a str,
        explicit_subjects: &[&str],
        generic_subjects: &[&str],
        answer_visible: bool,
    ) -> Option<(&'a str, bool)> {
        for subj in explicit_subjects {
            if let Some(rest) = text.strip_prefix(subj) {
                return Some((rest.trim(), true));
            }
        }
        if answer_visible {
            for subj in generic_subjects {
                if let Some(rest) = text.strip_prefix(subj) {
                    return Some((rest.trim(), false));
                }
            }
        }
        None
    }

    fn strip_trailing_subject<'a>(
        text: &'a str,
        explicit_subjects: &[&str],
        generic_subjects: &[&str],
    ) -> (&'a str, bool) {
        for subj in explicit_subjects {
            if let Some(head) = text.strip_suffix(subj) {
                return (head.trim(), true);
            }
        }
        for subj in generic_subjects {
            if let Some(head) = text.strip_suffix(subj) {
                return (head.trim(), false);
            }
        }
        (text, false)
    }

    // Pattern 1: <subject> + <verb> + <color> [optional trailing subject]
    // e.g. "字体改成白色", "回答框字体改回默认", "字色改成 #10B981"
    if let Some((after_subj, _is_explicit)) =
        match_subject(s, &explicit_subjects, &generic_subjects, answer_visible)
    {
        for v in verbs {
            if let Some(after_verb) = after_subj.strip_prefix(v) {
                let tail = after_verb.trim();
                if let Some(c) = parse_exact_color_token(tail) {
                    return Some(c);
                }
                let (color_part, _) =
                    strip_trailing_subject(tail, &explicit_subjects, &generic_subjects);
                if let Some(c) = parse_exact_color_token(color_part) {
                    return Some(c);
                }
            }
        }
    }

    // Pattern 2: <verb> + <subject> + <prep> + <color>
    // e.g. "修改回答字体的颜色为绿色", "调整字体颜色成红色"
    for v in verbs {
        if let Some(after_verb) = s.strip_prefix(v) {
            let after_verb = after_verb.trim();
            if let Some((after_subj, _is_explicit)) =
                match_subject(after_verb, &explicit_subjects, &generic_subjects, answer_visible)
            {
                for p in preps {
                    if let Some(color_str) = after_subj.strip_prefix(p) {
                        if let Some(c) = parse_exact_color_token(color_str) {
                            return Some(c);
                        }
                    }
                }
            }
            // Pattern 3: <verb> + <color> + <subject>
            // e.g. "换成蓝色字体", "改回默认颜色", "用白色回答字体"
            let (color_part, explicit_tail) =
                strip_trailing_subject(after_verb, &explicit_subjects, &generic_subjects);
            if color_part != after_verb && (answer_visible || explicit_tail) {
                if let Some(c) = parse_exact_color_token(color_part) {
                    return Some(c);
                }
            }
        }
    }

    None
}

const CHAINED_ACTION_CONNECTORS: &[&str] = &[
    "并", "然后", "之后", "翻译后", "接着", "顺便", "and then", "then ", "after that",
];

const DIRECT_DESKTOP_ACTION_VERBS: &[&str] = &[
    "打开", "启动", "点击", "点一下", "关闭", "关掉", "退出", "保存", "新建", "创建",
    "删除", "清空", "卸载", "勾选", "取消勾选", "替换", "发送", "发给", "搜索", "搜一下",
    "查找", "输入", "写入", "写一篇", "写一封", "下载", "上传", "复制", "粘贴", "拖拽",
    "拖动", "滚动", "切换", "最小化", "最大化", "登录", "安装", "重装", "运行", "执行",
    "算一下", "计算", "加粗", "居中", "导出", "打印", "整理文件", "重命名", "移动到", "放到",
    "open ", "launch ", "click ", "close ", "save ", "delete ", "send ", "search ",
    "type ", "run ", "install ", "download ", "uninstall ", "check ", "replace ",
];

fn has_chained_action_connector(lower: &str) -> bool {
    CHAINED_ACTION_CONNECTORS.iter().any(|c| lower.contains(c))
}

/// Detects explicit imperative prefixes combined with a desktop verb (e.g. `"帮我打开"`,
/// `"请关闭"`, `"把..."`), which ALWAYS indicate an execution request even inside a question.
fn has_prefixed_imperative_action(lower: &str) -> bool {
    let s = lower.trim();
    if s.starts_with("把") || s.starts_with("将") {
        return true;
    }
    const IMPERATIVE_PREFIXES: &[&str] = &[
        "帮我", "请", "麻烦", "给我", "替我", "去", "立刻", "马上", "现在", "先",
    ];
    for pref in IMPERATIVE_PREFIXES {
        for verb in DIRECT_DESKTOP_ACTION_VERBS {
            let pat = format!("{pref}{verb}");
            if s.contains(&pat) {
                return true;
            }
        }
    }
    false
}

/// Detects direct imperative execution commands (either prefixed like `"帮我打开..."` / `"把..."`,
/// or bare leading desktop verb like `"打开浏览器..."`).
fn has_direct_imperative_action(lower: &str) -> bool {
    let s = lower.trim();
    has_prefixed_imperative_action(s) || DIRECT_DESKTOP_ACTION_VERBS.iter().any(|v| s.starts_with(v))
}

/// Detects explicit hypothetical / procedural / how-to / answer-only questions (e.g.
/// `"如果让你启动游戏，流程是什么"`, `"回答一下，如果让你启动一款游戏，流程是什么"`,
/// `"使用回答框回答刚刚的问题"`, `"如何关闭 Windows 自动更新？"`, `"启动游戏一般是什么步骤？"`),
/// while strictly rejecting any chained action or imperative desktop execution command.
fn looks_like_hypothetical_or_howto_inquiry(lower: &str) -> bool {
    if has_chained_action_connector(lower) || has_prefixed_imperative_action(lower) {
        return false;
    }
    // Conceptual procedural questions (even if topic starts with a gerund like "启动游戏一般是什么步骤？")
    let procedural_question_cues = [
        "流程是什么",
        "步骤是什么",
        "是什么流程",
        "是什么步骤",
        "一般流程",
        "一般步骤",
        "原理是什么",
    ];
    if procedural_question_cues.iter().any(|c| lower.contains(c)) {
        return true;
    }
    if has_direct_imperative_action(lower) {
        return false;
    }
    let explicit_answer_cues = [
        "回答一下",
        "回答刚才",
        "回答刚刚",
        "回答上面",
        "回答这个问题",
        "回答我的问题",
        "用回答框回答",
        "使用回答框回答",
        "在回答框里回答",
        "在回答框中回答",
    ];
    if explicit_answer_cues.iter().any(|c| lower.contains(c)) {
        return true;
    }
    let howto_question_cues = ["怎么操作", "如何操作", "怎么实现", "如何实现"];
    if howto_question_cues.iter().any(|c| lower.contains(c)) {
        return true;
    }
    let hypothetical_or_howto_prefix = [
        "如果让你", "假如让你", "假设让你", "如果要你", "怎么", "如何", "请问怎么", "请问如何",
        "how to ", "how do ", "what is the process", "if you were to ",
    ];
    let question_tail = ["什么", "怎么", "如何", "流程", "步骤", "方法", "原理", "?", "？"];
    if hypothetical_or_howto_prefix
        .iter()
        .any(|p| lower.starts_with(p) || lower.contains(&format!("，{p}")) || lower.contains(&format!(",{p}")))
        && question_tail.iter().any(|q| lower.contains(q))
    {
        return true;
    }
    false
}

/// Detects explicit desktop manipulation intent OR multi-step chained-action clauses (P0-B, P1-02)
/// so action goals like "帮我打开计算器好吗？", "帮我看看并勾选这个选项", or "把这段文字翻译后替换原文"
/// are NEVER misclassified as read-only inquiries eligible to skip Completion Verification.
fn looks_like_desktop_action_goal(goal: &str) -> bool {
    let lower = goal.trim().to_ascii_lowercase();
    if lower.is_empty() {
        return false;
    }
    has_chained_action_connector(&lower)
        || DIRECT_DESKTOP_ACTION_VERBS.iter().any(|c| lower.contains(c))
}

/// Pure classifier for whether a goal looks like a genuine read-only question / screen explanation /
/// hypothetical procedural question / translation / summarization (P0-B). Direct imperative desktop
/// actions and chained-action clauses ALWAYS disqualify it, and a bare trailing `?` alone never
/// grants Verifier exemption.
fn looks_like_inquiry_goal(goal: &str) -> bool {
    let trimmed = goal.trim();
    if trimmed.is_empty() {
        return false;
    }
    let lower = trimmed.to_ascii_lowercase();
    if has_chained_action_connector(&lower) {
        return false;
    }
    if looks_like_hypothetical_or_howto_inquiry(&lower) {
        return true;
    }
    if looks_like_desktop_action_goal(trimmed) {
        return false;
    }
    let inquiry_cues = [
        "什么", "为什么", "怎么回事", "解释", "翻译", "总结", "概括", "含义", "意思", "是谁",
        "多少", "哪里错了", "报错", "错误原因", "介绍一下", "讲一下", "说明一下", "分析一下",
        "你是谁", "什么模型", "用的模型", "看看这个", "帮我看", "怎么样", "如何",
        "what is", "what does", "what model", "why ", "explain", "translate", "summarize",
    ];
    inquiry_cues.iter().any(|c| lower.contains(c))
}

/// Pure, decoupled policy deciding Answer Card display vs Completion Verification bypass (P0-01, P0-B):
/// - Multi-step desktop tasks (`executed_physical_steps > 0`), previously rejected tasks
///   (`verify_reject_count > 0`), and tasks with mid-flight steering (`has_steer_history`)
///   NEVER bypass Completion Verification.
/// - Zero-step fast-path requires genuine read-only inquiry intent OR exact answer-card recolor intent.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct FinishDisplayPolicy {
    open_answer_card: bool,
    skip_verify: bool,
    preserve_existing_content: bool,
}

#[allow(clippy::too_many_arguments)]
fn classify_finish_policy(
    status: &str,
    executed_physical_steps: u32,
    verify_reject_count: u32,
    has_steer_history: bool,
    display_mode: Option<&str>,
    font_color: Option<&str>,
    keep_content: bool,
    goal: &str,
    answer_visible: bool,
) -> FinishDisplayPolicy {
    if status != "completed"
        || executed_physical_steps > 0
        || verify_reject_count > 0
        || has_steer_history
    {
        return FinishDisplayPolicy {
            open_answer_card: false,
            skip_verify: false,
            preserve_existing_content: false,
        };
    }

    let trusted_inquiry = looks_like_inquiry_goal(goal);
    // P1-02: bind recolor Verifier exemption strictly to the exact-template parser — zero substring fallback!
    let trusted_recolor =
        font_color.is_some() && parse_pure_answer_color_command(goal, answer_visible).is_some();

    let model_requested_toast = display_mode == Some("toast");
    let open_answer_card = (!model_requested_toast && trusted_inquiry) || trusted_recolor;
    let preserve_existing_content =
        open_answer_card && answer_visible && (keep_content || (trusted_recolor && !trusted_inquiry));

    FinishDisplayPolicy {
        open_answer_card,
        skip_verify: open_answer_card,
        preserve_existing_content,
    }
}

/// Distinguishes whether a goal explicitly targets LiteSkydive's Answer Card for an unparsed
/// pure recolor attempt (P1-03): requires an explicit Answer-Card subject (`回答框` / `显示框` /
/// `回答字体` / `回答的字`) so desktop formatting goals like `"把 Word 第一段字体改成绿色"` are
/// NEVER mistaken for an Answer Card recolor failure!
fn looks_like_unparsed_recolor_attempt(goal: &str) -> bool {
    let s = goal.trim();
    if s.is_empty() || looks_like_desktop_action_goal(s) || looks_like_inquiry_goal(s) {
        return false;
    }
    let has_explicit_answer_card_subject = [
        "回答框",
        "显示框",
        "回答字体",
        "回答的字",
        "回答字色",
        "回答颜色",
    ]
    .iter()
    .any(|k| s.contains(k));
    let has_change_cue = ["改", "换", "变", "设", "调", "恢复", "切换", "弄", "成", "用", "#"]
        .iter()
        .any(|k| s.contains(k));
    has_explicit_answer_card_subject && has_change_cue
}

/// Guards against false "color changed" completions when a model returns `font_color` in `finish`
/// but engineering did not apply it (P1-04 / P1-03):
/// - `status == "blocked"` ALWAYS preserves `base_summary` verbatim (never hides login/handoff prompt).
/// - ONLY explicit Answer-Card unparsed recolor goals replace false "已改色" with honest guidance.
/// - Normal desktop tasks (including `"把 Word 第一段字体改成绿色"`) preserve `base_summary` and
///   only append `"（未应用附加字体颜色变更）"`.
/// - When `verified == false`, the unverified warning is ALWAYS appended AFTER recolor guarding so
///   it can NEVER be overwritten!
fn guard_unapplied_font_color_summary(
    status: &str,
    goal: &str,
    base_summary: &str,
    applied_color: bool,
    proposed_font_color: Option<&str>,
    verified: bool,
) -> String {
    let core = if applied_color || proposed_font_color.is_none() || status == "blocked" {
        base_summary.to_string()
    } else if looks_like_unparsed_recolor_attempt(goal) {
        "未能确认改色指令，未修改回答框字体颜色；请输入如「把回答框字体改成绿色」".to_string()
    } else {
        format!("{base_summary}（未应用附加字体颜色变更）")
    };

    if !verified && status == "completed" {
        format!("{core}（复核服务暂不可用，按主控结果结束，请核对）")
    } else {
        core
    }
}

/// Decision produced by draining all currently queued commands during the fast color path (P1-01):
/// distinguishes unrecoverable `Stop` from recoverable typing-pause `Interrupt` so an `Interrupt`
/// queued alongside a `Steer` (in either order) NEVER drops the user's steer!
#[derive(Debug, Clone, PartialEq, Eq)]
enum FastColorCmdDecision {
    Proceed,
    Stopped,
    Interrupted,
    Steered(String),
}

fn drain_fast_color_commands(
    cmd_rx: &mut mpsc::UnboundedReceiver<RunnerCommand>,
) -> FastColorCmdDecision {
    let mut stopped = false;
    let mut interrupted = false;
    let mut latest_steer: Option<String> = None;

    while let Ok(cmd) = cmd_rx.try_recv() {
        match cmd {
            RunnerCommand::Stop => {
                stopped = true;
            }
            RunnerCommand::Steer(new_text) => {
                latest_steer = Some(new_text);
                interrupted = false;
            }
            RunnerCommand::Interrupt => {
                interrupted = true;
            }
            RunnerCommand::Resume => {
                interrupted = false;
            }
            _ => {}
        }
    }

    if stopped {
        FastColorCmdDecision::Stopped
    } else if let Some(text) = latest_steer {
        FastColorCmdDecision::Steered(text)
    } else if interrupted {
        FastColorCmdDecision::Interrupted
    } else {
        FastColorCmdDecision::Proceed
    }
}

/// Settles a fast-path color task cleanly so a Revision change during disk save can NEVER
/// leave an orphan `active=true` task without a Runner (P0-A).
fn settle_fast_color_task(
    agent: &AgentController,
    task_id: u64,
    start_rev: u64,
    msg: &str,
) -> Option<crate::agent::RuntimeState> {
    if !agent.is_active_task(task_id) {
        return None;
    }
    if agent.current_revision() == start_rev {
        Some(agent.finish_task(task_id, "completed", msg))
    } else {
        Some(agent.finish_task(
            task_id,
            "stopped",
            &format!("{msg}（期间收到打断，已结束快捷改色）"),
        ))
    }
}

/// Outcome of atomic fast-color settlement under `active_runner_tx` (P1-01).
#[derive(Debug)]
enum FastColorExit {
    ContinueSteer(String),
    Settled(Option<crate::agent::RuntimeState>),
}

/// Atomically drains pending commands, settles the fast-color task, and clears `active_runner_tx`
/// under the SAME `active_runner_tx` mutex used by `app::submit_or_steer_atomic` (P1-01).
/// Used uniformly by `Stopped`, `Interrupted`, and post-save final exit paths so NO early exit
/// can ever race with and discard a newly submitted `Steer`.
fn try_settle_fast_color_atomic(
    agent: &AgentController,
    runner_slot: &Mutex<Option<(u64, mpsc::UnboundedSender<RunnerCommand>)>>,
    cmd_rx: &mut mpsc::UnboundedReceiver<RunnerCommand>,
    task_id: u64,
    start_rev: Option<u64>,
    msg: &str,
    allow_steer_rescue: bool,
) -> FastColorExit {
    let mut slot = runner_slot.lock().unwrap();
    if allow_steer_rescue {
        if let FastColorCmdDecision::Steered(new_text) = drain_fast_color_commands(cmd_rx) {
            if agent.is_active_task(task_id) {
                return FastColorExit::ContinueSteer(new_text);
            }
        }
    }
    let rt = match start_rev {
        Some(rev) => settle_fast_color_task(agent, task_id, rev, msg),
        None if agent.is_active_task(task_id) => Some(agent.finish_task(task_id, "stopped", msg)),
        None => None,
    };
    if let Some((tid, _)) = slot.as_ref() {
        if *tid == task_id {
            *slot = None;
        }
    }
    FastColorExit::Settled(rt)
}

/// Authorizes `"restart_admin"` prompt choice strictly for `PendingInteraction::UipiBlocked` (P1-01).
fn is_authorized_admin_restart_choice(interaction: &PendingInteraction, choice: &str) -> bool {
    choice == "restart_admin" && matches!(interaction, PendingInteraction::UipiBlocked)
}

/// Distinguishes read-only NL memory questions ("你记得我用什么浏览器吗") from memory mutations
/// ("记住...", "忘掉...") so queries display cleanly in the Answer Card while mutations stay toasts.
fn is_nl_memory_query(input: &str) -> bool {
    let trimmed = input.trim();
    if trimmed.contains("记住")
        || trimmed.contains("忘掉")
        || trimmed.contains("忘记")
        || trimmed.contains("删除")
        || trimmed.contains("改成")
        || trimmed.contains("改为")
        || trimmed.contains("修改")
        || trimmed.contains("不要默认")
    {
        return false;
    }
    trimmed.ends_with('?')
        || trimmed.ends_with('？')
        || trimmed.contains("记得")
        || trimmed.contains("哪些偏好")
        || trimmed.contains("什么偏好")
        || trimmed.contains("什么习惯")
}

/// Runs the complete Dual-Channel execution loop with M3 on-demand Planner, conditional verification,
/// dual-signal high-risk confirmation, cost/step budget guardrails, and full P0/P1 safety fences.
pub async fn run_task(
    app: AppHandle,
    task_id: u64,
    mut goal: String,
    cfg: AppConfig,
    mut cmd_rx: mpsc::UnboundedReceiver<RunnerCommand>,
) {
    let state = app.state::<AppState>();
    let agent = state.agent.clone();
    // P0-01: capture THIS task's dedicated irreversible Arc<AtomicBool> latch once at start
    // so starting a later task can NEVER reset or race with this task's final privacy check!
    let task_privacy_latch = agent.task_privacy_latch(task_id);

    // Zero-latency local fast path when the Answer Card is already open (or user explicitly
    // references the answer box) and asks purely to change its font color (P0-A, P1-A, P2-03).
    // - Never discards a queued `Steer` (either handles consecutive color steer or falls through
    //   into the normal Runner loop with `goal = new_text`).
    // - Always settles `agent` before exiting so no orphan `active=true` task can ever remain!
    loop {
        let answer_open_now = is_answer_card_visible_ext(&app);
        let Some((hex, label)) = parse_pure_answer_color_command(&goal, answer_open_now) else {
            break;
        };

        // P1-01: drain the entire queued batch distinguishing Stop vs recoverable Interrupt so
        // `Interrupt -> Steer` and `Steer -> Interrupt` NEVER drop a queued Steer!
        // Every exit path uses `try_settle_fast_color_atomic` under the shared `active_runner_tx` lock.
        match drain_fast_color_commands(&mut cmd_rx) {
            FastColorCmdDecision::Stopped => {
                if let FastColorExit::Settled(Some(rt)) = try_settle_fast_color_atomic(
                    &agent,
                    &state.active_runner_tx,
                    &mut cmd_rx,
                    task_id,
                    None,
                    "已取消字体颜色修改",
                    false,
                ) {
                    broadcast_runtime_state_ext(&app, &rt);
                }
                return;
            }
            FastColorCmdDecision::Steered(new_text) => {
                goal = new_text;
                continue;
            }
            FastColorCmdDecision::Interrupted => {
                match try_settle_fast_color_atomic(
                    &agent,
                    &state.active_runner_tx,
                    &mut cmd_rx,
                    task_id,
                    None,
                    "已取消字体颜色修改",
                    true,
                ) {
                    FastColorExit::ContinueSteer(new_text) => {
                        goal = new_text;
                        continue;
                    }
                    FastColorExit::Settled(rt) => {
                        if let Some(rt) = rt {
                            broadcast_runtime_state_ext(&app, &rt);
                        }
                        return;
                    }
                }
            }
            FastColorCmdDecision::Proceed => {}
        }

        let start_rev = agent.current_revision();
        if !agent.is_active_task(task_id) {
            let mut slot = state.active_runner_tx.lock().unwrap();
            if let Some((tid, _)) = slot.as_ref() {
                if *tid == task_id {
                    *slot = None;
                }
            }
            return;
        }

        let msg = if is_answer_card_visible_ext(&app) {
            match show_answer_card_ext(&app, &goal, "", Some(&hex), true) {
                Ok(()) => format!("已将回答框字体颜色改为{label}"),
                Err(e) => format!("回答框本次已改为{label}，但配置保存失败：{e}"),
            }
        } else {
            match persist_answer_font_color_ext(&app, &hex) {
                Ok(_) => format!("已将默认回答字体颜色改为{label}"),
                Err(e) => format!("保存回答字体颜色失败：{e}"),
            }
        };

        // P0-A + P1-01: Hold `active_runner_tx` across final command drain, task settlement, and
        // slot cleanup so no concurrent `submit_task` Steer can slip in between drain and settle!
        match try_settle_fast_color_atomic(
            &agent,
            &state.active_runner_tx,
            &mut cmd_rx,
            task_id,
            Some(start_rev),
            &msg,
            true,
        ) {
            FastColorExit::ContinueSteer(new_text) => {
                goal = new_text;
                continue;
            }
            FastColorExit::Settled(rt) => {
                if let Some(rt) = rt {
                    broadcast_runtime_state_ext(&app, &rt);
                }
                return;
            }
        }
    }

    // M4.3 + P1-01: Pure natural-language memory management fast-path ("记住...", "忘掉...", "你记得我...吗")
    // Runs synchronously with zero WebSocket / screen overhead, handles mid-flight Steer/Interrupt/Stop,
    // and ALWAYS settles `agent` before exiting so no orphaned active task is ever left behind!
    if is_pure_nl_memory_command(&goal) {
        let priv_flag = agent.privacy_shield_flag();
        let mut current_goal = goal.clone();

        loop {
            let expected_rev = agent.current_revision();
            let wait_label = if is_nl_memory_query(&current_goal) {
                "正在查找记忆…"
            } else {
                "正在梳理记忆…"
            };
            if let Some(rt) = agent.set_planner_wait(task_id, Some(wait_label.to_string())) {
                broadcast_runtime_state_ext(&app, &rt);
            }
            enum NlWaitOutcome {
                Done(Option<Result<String, String>>),
                Steered(String),
                Cancelled,
            }
            let wait_res = {
                let nl_fut = run_interruptible_future(
                    &agent,
                    task_id,
                    expected_rev,
                    handle_natural_language_memory(
                        &app,
                        &agent,
                        task_id,
                        expected_rev,
                        &cfg,
                        &current_goal,
                        &priv_flag,
                    ),
                );
                tokio::pin!(nl_fut);
                loop {
                    tokio::select! {
                        biased;
                        cmd = cmd_rx.recv() => {
                            match cmd {
                                Some(RunnerCommand::Steer(new_text)) => {
                                    break NlWaitOutcome::Steered(new_text);
                                }
                                Some(RunnerCommand::Stop)
                                | Some(RunnerCommand::Interrupt)
                                | None => break NlWaitOutcome::Cancelled,
                                _ => {}
                            }
                        }
                        res = &mut nl_fut => break NlWaitOutcome::Done(res),
                    }
                }
            };

            match wait_res {
                NlWaitOutcome::Steered(new_text) => {
                    if is_pure_nl_memory_command(&new_text) && agent.is_active_task(task_id) {
                        current_goal = new_text;
                        continue;
                    }
                    if agent.is_active_task(task_id) {
                        let rt = agent.finish_task(
                            task_id,
                            "stopped",
                            "已取消刚才的记忆请求，请重新发送桌面任务",
                        );
                        broadcast_runtime_state_ext(&app, &rt);
                    }
                    break;
                }
                NlWaitOutcome::Cancelled => {
                    // P1-01: never leave an active task without a Runner!
                    if agent.is_active_task(task_id) {
                        let rt = agent.finish_task(task_id, "stopped", "已取消记忆请求");
                        broadcast_runtime_state_ext(&app, &rt);
                    }
                    break;
                }
                NlWaitOutcome::Done(outcome) => {
                    if agent.is_active_task(task_id) && agent.current_revision() == expected_rev {
                        match outcome {
                            Some(Ok(msg)) => {
                                if is_nl_memory_query(&current_goal) {
                                    let _ = show_answer_card_ext(&app, &current_goal, &msg, None, false);
                                }
                                let rt = agent.finish_task(task_id, "completed", &msg);
                                broadcast_runtime_state_ext(&app, &rt);
                            }
                            Some(Err(err)) => {
                                let rt = agent.fail_task(task_id, &err);
                                broadcast_runtime_state_ext(&app, &rt);
                            }
                            None => {
                                let rt = agent.finish_task(task_id, "stopped", "已取消记忆请求");
                                broadcast_runtime_state_ext(&app, &rt);
                            }
                        }
                    } else if agent.is_active_task(task_id) {
                        let rt = agent.finish_task(task_id, "stopped", "记忆请求已被中断取消");
                        broadcast_runtime_state_ext(&app, &rt);
                    }
                    break;
                }
            }
        }

        let mut slot = state.active_runner_tx.lock().unwrap();
        if let Some((tid, _)) = slot.as_ref() {
            if *tid == task_id {
                *slot = None;
            }
        }
        return;
    }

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
    // P1-05: Factual-only scratchpad (observed actions, receipts & user steers — ZERO Planner/memory advice)
    // passed exclusively to Completion Verifier so Verifier stays strictly independent!
    let mut factual_scratchpad = String::new();
    let mut steer_history = String::new();
    let mut recent_step_summaries: Vec<String> = Vec::new();
    let mut step_num: u32 = 0;
    // Counts actual physical desktop interactions (Click/Move/Drag/Scroll/TypeText/PressKey),
    // excluding observation-only primitives (`Wait` / `RequestZoom` / `ConsultPlanner`).
    // Used to strictly gate the on-screen Answer Card to inquiry/Q&A requests only.
    let mut executed_physical_steps: u32 = 0;
    let mut total_model_turns: u32 = 0;
    let mut planner_consult_count: u32 = 0;
    let mut max_steps: u32 = cfg.max_steps_per_task.max(5);
    let mut total_in_tokens: u64 = 0;
    let mut total_out_tokens: u64 = 0;
    let mut total_cost_cny: f64 = 0.0;
    let mut latest_today_cost_cny: f64 = telemetry::load_usage_stats().today_cost_cny;
    let mut unknown_price_calls: u64 = 0;
    let privacy_shield_flag = agent.privacy_shield_flag();
    let mut privacy_touched = false;
    let allow_privacy_once = Arc::new(AtomicBool::new(false));
    let mut consecutive_malformed: u32 = 0;
    let mut consecutive_recoverable_errors: u32 = 0;
    let mut consecutive_text_nudges: u32 = 0;
    let mut reconnect_attempts: u32 = 0;

    // P0-01 / P0-04: Immutable turn identity tracking
    let mut turn_seq: u64 = 0;
    let mut active_turn = TurnContext::default();

    // P1-07: Two-stage + absolute turn deadlines (subtitles cannot infinitely extend a step)
    let mut turn_started = Instant::now();
    let mut first_event_received = false;
    let mut first_event_deadline = Instant::now() + Duration::from_secs(FIRST_EVENT_TIMEOUT_SECS);
    let mut turn_hard_deadline = Instant::now() + Duration::from_secs(TURN_HARD_DEADLINE_SECS);

    // M3 state: stagnation, completion verification, unified active prompt, budget guard
    let mut stagnation = StagnationTracker::default();
    let mut verify_reject_count: u32 = 0;
    let mut last_verify_reject_reason: Option<String> = None;
    let mut last_action_screen_changed = false;
    let mut last_action_settled = false;
    let mut last_action_ok = false;
    let mut budget_guard = BudgetGuard::new(cfg.max_task_cost_cny, cfg.max_daily_cost_cny);
    let mut active_prompt: Option<ActivePrompt> = None;
    let mut terminal_input_buf = String::new();
    let mut last_terminal_hwnd: Option<isize> = None;
    let mut my_overlay_gen: Option<u64> = None;
    let mut disconnected_while_paused = false;

    // M4 memory tracking: Tier-1 recall, adoption tracking, two-level Session Bypass, sanitized trace
    let mut has_explicit_memory_intent = contains_explicit_memory_intent(&goal);
    let mut steer_count: u32 = 0;
    let mut sanitized_steers: Vec<String> = Vec::new();
    let mut stagnation_events: u32 = 0;
    let mut session_bypassed_ids: HashSet<String> = HashSet::new();
    let mut bypass_level1_triggered = false;
    let mut bypass_level2_rebuilt = false;
    let mut adopted_memory_ids: HashSet<String> = HashSet::new();
    // IDs of Planner-surfaced Candidate/Demoted memories (kept separate so arbitrary actions never auto-promote them).
    let mut candidate_memory_ids: HashSet<String> = HashSet::new();
    let mut verified_app_memory_adopted = false;
    let mut memory_usage_map: BTreeMap<String, MemoryUsageRecord> = BTreeMap::new();
    let mut involved_apps_set: HashSet<String> = HashSet::new();
    let mut sanitized_steps: Vec<SanitizedStep> = Vec::new();
    let mut external_failure_cause = ExternalFailureCause::None;
    let mut final_summary_text = String::new();

    let initial_memory_bundle = load_and_recall_tier1(&goal, &session_bypassed_ids);
    for app_k in &initial_memory_bundle.matched_app_keys {
        involved_apps_set.insert(app_k.clone());
    }
    let init_ts = memory::now_ms();
    for r in &initial_memory_bundle.injected_refs {
        memory_usage_map.insert(
            r.memory_id.clone(),
            MemoryUsageRecord {
                memory_id: r.memory_id.clone(),
                scope: r.scope.clone(),
                app_key: r.app_key.clone(),
                injected_at: init_ts,
                matched_steps: Vec::new(),
                outcome: "injected".to_string(),
            },
        );
    }
    if !initial_memory_bundle.injected_refs.is_empty() {
        tracing::info!(
            task_id = task_id,
            recalled = initial_memory_bundle.injected_refs.len(),
            chars = initial_memory_bundle.prompt_block.chars().count(),
            "已按确定性召回注入轻量长期记忆（Tier-1）"
        );
    }

    let model_identity_block = format_runtime_model_identity(&cfg);
    let sys_prompt = build_controller_system_prompt_full(
        &goal,
        &steer_history,
        &initial_memory_bundle.prompt_block,
        &model_identity_block,
    );
    let connected = match open_controller_session(
        &cfg,
        sys_prompt,
        Some(agent.privacy_shield_flag()),
    )
    .await
    {
        Ok(c) => c,
        Err(e) => {
            let rt = agent.fail_task(task_id, &format!("连接模型失败: {e}"));
            broadcast_runtime_state_ext(&app, &rt);
            return;
        }
    };

    // P2-03: verify task is STILL active after async connect before touching Overlay or hot-stream!
    if !agent.is_active_task(task_id) {
        let _ = connected.session.close().await;
        return;
    }

    let mut session: Arc<dyn ModelSession> = connected.session;
    session.bind_privacy_shield_flag(agent.privacy_shield_flag());
    let mut events_rx = connected.events;
    let protocol_id = session.protocol_id().to_string();

    let mut trace = TraceRecorder::start(
        cfg.trace_recording_enabled,
        cfg.max_stored_traces,
        task_slug.clone(),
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
        subtitle_position: cfg.subtitle_position.clone(),
        opacity: cfg.overlay_opacity,
    };
    if agent.is_active_task(task_id) {
        if let Ok((_, gen)) = show_overlay_ext(&app, &cfg, &init_dir) {
            my_overlay_gen = Some(gen);
        }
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

    let mut awaiting_model: bool;
    let mut timeout_retried = false;
    let mut final_outcome = "stopped";
    let mut unanswered_call_ids: Vec<String> = Vec::new();
    let mut desync_rebuild_count: u32 = 0;

    // Allocates a fresh TurnContext bound to the current Agent revision and resets turn deadlines (P0-01, P1-07)
    macro_rules! alloc_turn {
        () => {{
            let old_turn = active_turn;
            turn_seq = turn_seq.wrapping_add(1).max(1);
            active_turn = TurnContext {
                revision: agent.current_revision(),
                turn_id: turn_seq,
            };
            tracing::info!(
                target: "minicpm_wire",
                "ALLOC_TURN task_id={} old={:?} new={:?}",
                task_id,
                old_turn,
                active_turn
            );
            turn_started = Instant::now();
            first_event_received = false;
            let (first_secs, hard_secs) = protocol_turn_timeouts(session.protocol_id());
            first_event_deadline = turn_started + Duration::from_secs(first_secs);
            turn_hard_deadline = turn_started + Duration::from_secs(hard_secs);
            active_turn
        }};
    }

    // Flush any tool calls that arrived while paused/superseded so FC history never lacks outputs (P1-03).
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
                if let Err(e) = session.deliver_tool_outputs_only(outputs).await {
                    let s_now = agent.snapshot();
                    let is_paused_now = s_now.pause_reason.is_some()
                        || s_now.privacy_shield
                        || active_prompt.is_some();
                    if is_paused_now {
                        tracing::warn!(task_id = task_id, error = %e, "暂停态补发未回答工具回执失败，标记恢复时重建会话");
                        disconnected_while_paused = true;
                    } else {
                        // P1-01: NEVER disable events_rx while actively running — keep receiving StreamClosed to auto-reconnect!
                        tracing::warn!(task_id = task_id, error = %e, "运行态补发工具回执失败，保持事件循环以触发自动重连");
                    }
                }
            }
        }};
    }

    // Atomically replaces active_prompt while settling any previous prompt's call_id (P1-02).
    macro_rules! set_active_prompt {
        ($id:expr, $interaction:expr) => {{
            let old = active_prompt.replace(ActivePrompt {
                id: $id,
                kind: $interaction,
            });
            settle_replaced_prompt(old, &mut unanswered_call_ids);
            flush_unanswered_outputs!();
        }};
    }

    // Pause immediately with a privacy prompt card, settling any superseded prompt and purging cached pixels (P0-03, P1-02).
    macro_rules! trigger_privacy_pause {
        ($matched:expr) => {{
            let matched_str: String = $matched;
            privacy_touched = true;
            agent.mark_task_privacy_touched(task_id);
            trace.mark_privacy_touched();
            external_failure_cause = ExternalFailureCause::PrivacyPause;
            hot_stream.clear_cache();
            session.clear_cached_frame().await;
            let _ = session.interrupt().await;
            awaiting_model = false;
            let card_id = uuid::Uuid::new_v4().to_string();
            set_active_prompt!(card_id.clone(), PendingInteraction::Privacy);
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

    // Record model/planner usage under explicit category ("controller" | "planner" | "learning")
    // and return current daily total cost.
    macro_rules! record_usage_only {
        ($provider_id:expr, $model_name:expr, $usage:expr) => {{
            record_usage_only!("controller", $provider_id, $model_name, $usage)
        }};
        ($category:expr, $provider_id:expr, $model_name:expr, $usage:expr) => {{
            let u: TokenUsage = $usage;
            total_in_tokens = total_in_tokens.saturating_add(u.input_tokens);
            total_out_tokens = total_out_tokens.saturating_add(u.output_tokens);
            let (snap, cost_opt) = telemetry::record_model_usage_with_category(
                $category,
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
                        "模型单价未知，费用熔断依赖步数/回合护栏兜底"
                    );
                }
            }
            let _ = app.emit("usage-updated", &snap);
            latest_today_cost_cny = snap.today_cost_cny;
            snap.today_cost_cny
        }};
    }

    // Pause with a budget prompt card for a given `BudgetExceedKind` (returns true if triggered).
    macro_rules! pause_for_cost_exceed {
        ($exceed:expr, $today_cny:expr) => {{
            let exceed_val: BudgetExceedKind = $exceed;
            let today_val: f64 = $today_cny;
            let _ = session.interrupt().await;
            awaiting_model = false;
            let card_id = uuid::Uuid::new_v4().to_string();
            set_active_prompt!(
                card_id.clone(),
                PendingInteraction::Budget(PendingBudgetKind::Cost(exceed_val.clone()))
            );
            let (title, detail) = match &exceed_val {
                BudgetExceedKind::TaskCost {
                    current_cny,
                    limit_cny,
                } => (
                    format!("单任务费用已达上限（¥{current_cny:.3} / ¥{limit_cny:.2}）"),
                    format!(
                        "当前任务已消耗约 {} Tokens（估算 ¥{current_cny:.3}），当日累计 ¥{today_val:.3}。是否临时提高本次上限继续？",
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
        }};
    }

    // Helper macro: pause with actionable UIPI elevation card (shared by normal + High-Risk paths, P1-01/P1-02)
    macro_rules! pause_for_uipi_blocked {
        ($detail:expr) => {{
            let _ = session.interrupt().await;
            awaiting_model = false;
            let card_id = uuid::Uuid::new_v4().to_string();
            set_active_prompt!(card_id.clone(), PendingInteraction::UipiBlocked);
            let card = UserPromptCard {
                id: card_id,
                kind: "manual".to_string(),
                title: "目标窗口为管理员权限，普通权限无法点击".to_string(),
                detail: format!(
                    "{}。你可以先手动点击后点「已手动操作，继续」，或点击「以管理员重启」后重新执行。",
                    $detail
                ),
                risk_level: "medium".to_string(),
                options: vec![
                    UserPromptOption {
                        id: "stop".to_string(),
                        label: "停止任务".to_string(),
                        style: "secondary".to_string(),
                    },
                    UserPromptOption {
                        id: "restart_admin".to_string(),
                        label: "以管理员重启".to_string(),
                        style: "secondary".to_string(),
                    },
                    UserPromptOption {
                        id: "continue".to_string(),
                        label: "已手动操作，继续".to_string(),
                        style: "primary".to_string(),
                    },
                ],
            };
            update_subtitle(&app, &cfg, "目标窗口处于管理员权限，等待手动操作或提权重启…");
            if let Some(rt) = agent.pause_with_prompt(task_id, "manual", card) {
                show_pill_ext(&app, false);
                broadcast_runtime_state_ext(&app, &rt);
            }
        }};
    }

    // Helper macro: pause with `VerifyNeedsUser` card for `Action::Finish` (P0-05)
    macro_rules! pause_for_verify_user {
        ($call_id:expr, $summary:expr, $reason:expr) => {{
            awaiting_model = false;
            let card_id = uuid::Uuid::new_v4().to_string();
            let summary_val: String = $summary;
            let reason_val: String = $reason;
            set_active_prompt!(
                card_id.clone(),
                PendingInteraction::VerifyNeedsUser(PendingVerifyFinish {
                    call_id: $call_id,
                    summary: summary_val.clone(),
                })
            );
            let card = UserPromptCard {
                id: card_id,
                kind: "ask_user".to_string(),
                title: "任务完成状态需要你确认".to_string(),
                detail: format!("核验意见：{reason_val}（主控总结：{summary_val}）"),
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
        }};
    }

    // Initial task turn: P0-03 privacy-gated capture before sending first frame!
    tokio::time::sleep(Duration::from_millis(80)).await;
    match capture_safe_jpeg_bytes(&cfg, &agent, allow_privacy_once.load(Ordering::Acquire), task_id).await {
        Ok(jpg) => {
            let init_b64 = BASE64.encode(&jpg);
            if let Err(e) = session.push_frame(init_b64, true).await {
                hot_stream.stop();
                let _ = session.close().await;
                let rt = agent.fail_task(task_id, &format!("压缩或缓存初始画面失败: {e}"));
                if privacy_touched || task_privacy_latch.load(Ordering::Acquire) {
                    trace.mark_privacy_touched();
                }
                trace.finalize("failed", 0, 0.0);
                if let Some(gen) = my_overlay_gen {
                    hide_overlay_if_gen_ext(&app, &cfg, gen);
                }
                broadcast_runtime_state_ext(&app, &rt);
                return;
            }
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
                if privacy_touched || task_privacy_latch.load(Ordering::Acquire) {
                    trace.mark_privacy_touched();
                }
                trace.finalize("failed", 0, 0.0);
                if let Some(gen) = my_overlay_gen {
                    hide_overlay_if_gen_ext(&app, &cfg, gen);
                }
                broadcast_runtime_state_ext(&app, &rt);
                return;
            }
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
            if privacy_touched || task_privacy_latch.load(Ordering::Acquire) {
                trace.mark_privacy_touched();
            }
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

        // P1-07: strict two-stage + absolute turn deadline (never extended indefinitely by subtitles)
        let effective_deadline = if awaiting_model
            && !disconnected_while_paused
            && agent.snapshot().pause_reason.is_none()
        {
            if first_event_received {
                turn_hard_deadline
            } else {
                first_event_deadline.min(turn_hard_deadline)
            }
        } else {
            Instant::now() + Duration::from_secs(3600)
        };

        tokio::select! {
            biased;

            cmd = cmd_rx.recv() => {
                match cmd {
                    Some(RunnerCommand::Stop) | None => {
                        let _ = session.interrupt().await;
                        external_failure_cause = ExternalFailureCause::UserCancelled;
                        final_outcome = "stopped";
                        break 'main_loop;
                    }
                    Some(RunnerCommand::Interrupt) => {
                        tracing::info!(task_id = task_id, "收到 Interrupt 指令（打字暂停/急停前打断），当前 pause_reason={:?}", agent.snapshot().pause_reason);
                        let _ = session.interrupt().await;
                        let snap_int = agent.snapshot();
                        if snap_int.privacy_shield {
                            privacy_touched = true;
                            trace.mark_privacy_touched();
                            external_failure_cause = ExternalFailureCause::PrivacyPause;
                            hot_stream.clear_cache();
                            session.clear_cached_frame().await;
                        } else if snap_int.pause_reason.as_deref() == Some("mouse") {
                            external_failure_cause = ExternalFailureCause::HumanTakeover;
                        }
                        awaiting_model = false;
                    }
                    Some(RunnerCommand::Steer(steer_text)) => {
                        let _ = session.interrupt().await;
                        stagnation.reset_counters();
                        steer_count = steer_count.saturating_add(1);
                        if contains_explicit_memory_intent(&steer_text) {
                            has_explicit_memory_intent = true;
                        }
                        sanitized_steers.push(sanitize_free_text(&steer_text, 140));
                        steer_history.push_str(&format!("- 用户中途补充/纠偏：{steer_text}\n"));
                        append_scratchpad(&mut scratchpad, &format!("- 用户纠偏要求：{steer_text}"));
                        append_scratchpad(&mut factual_scratchpad, &format!("- 用户纠偏要求：{steer_text}"));

                        let prev_prompt = active_prompt.take();
                        if disconnected_while_paused {
                            settle_replaced_prompt(prev_prompt, &mut unanswered_call_ids);
                            unanswered_call_ids.clear();
                            let turn = alloc_turn!();
                            match rebuild_clean_session(&cfg, &agent, task_id, &goal, &format!("{}\n{}", steer_history, scratchpad), &session_bypassed_ids, session.clone(), &mut hot_stream, &priv_tx, &allow_privacy_once, format!("用户中途纠偏指令（优先级最高）：{steer_text}\n请结合最新桌面截图立即调整后续操作。"), turn).await {
                                Ok((s, ev, hs)) => {
                                    session = s; events_rx = ev; hot_stream = hs;
                                    disconnected_while_paused = false;
                                    awaiting_model = true; timeout_retried = false;
                                }
                                Err(RebuildError::PrivacyBlacklist(m)) => {
                                    trigger_privacy_pause!(m);
                                }
                                Err(RebuildError::PrivacyShieldOrPaused) => {
                                    awaiting_model = false;
                                }
                                Err(RebuildError::Fatal(e)) => {
                                    let rt = agent.fail_task(task_id, &format!("纠偏重连失败: {e}"));
                                    broadcast_runtime_state_ext(&app, &rt);
                                    final_outcome = "failed";
                                    break 'main_loop;
                                }
                            }
                            show_pill_ext(&app, false);
                            continue;
                        }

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
                                settle_replaced_prompt(prev_prompt, &mut unanswered_call_ids);
                                flush_unanswered_outputs!();
                                trigger_privacy_pause!(m);
                                continue;
                            }
                            Err(_) => {
                                settle_replaced_prompt(prev_prompt, &mut unanswered_call_ids);
                                flush_unanswered_outputs!();
                                awaiting_model = false;
                                continue;
                            }
                        };
                        let b64 = BASE64.encode(&safe_jpg);
                        let _ = session.push_frame(b64.clone(), true).await;
                        let turn = alloc_turn!();

                        match prev_prompt.map(|p| p.kind) {
                            Some(PendingInteraction::HighRisk(hr)) => {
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
                            }
                            Some(PendingInteraction::VerifyNeedsUser(vf)) => {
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
                            }
                            Some(PendingInteraction::AskUser { call_id }) => {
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
                            }
                            _ => {
                                flush_unanswered_outputs!();
                                let _ = session.send_user_text(
                                    format!("用户中途纠偏指令（优先级最高）：{steer_text}\n请结合最新桌面截图立即调整后续操作。"),
                                    true,
                                    turn,
                                ).await;
                            }
                        }
                        awaiting_model = true;
                        timeout_retried = false;
                        consecutive_recoverable_errors = 0;
                        consecutive_text_nudges = 0;
                        show_pill_ext(&app, false);
                    }
                    Some(RunnerCommand::Resume) => {
                        let prev = active_prompt.take();
                        let need_rebuild = disconnected_while_paused
                            || matches!(
                                prev.as_ref().map(|p| &p.kind),
                                Some(PendingInteraction::ContentFilter | PendingInteraction::Timeout)
                            );
                        settle_replaced_prompt(prev, &mut unanswered_call_ids);
                        stagnation.reset_counters();

                        if !need_rebuild && awaiting_model && agent.snapshot().pause_reason.is_none() {
                            tracing::info!(task_id = task_id, "忽略重复的 Resume（当前已有回合在等待模型响应）");
                            continue;
                        }
                        if need_rebuild {
                            unanswered_call_ids.clear();
                            let turn = alloc_turn!();
                            match rebuild_clean_session(&cfg, &agent, task_id, &goal, &format!("{}\n{}", steer_history, scratchpad), &session_bypassed_ids, session.clone(), &mut hot_stream, &priv_tx, &allow_privacy_once, "用户已恢复任务，请基于最新桌面画面继续执行原任务。".to_string(), turn).await {
                                Ok((s, ev, hs)) => {
                                    session = s; events_rx = ev; hot_stream = hs;
                                    disconnected_while_paused = false;
                                    awaiting_model = true; timeout_retried = false;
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
                            if disconnected_while_paused {
                                continue;
                            }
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
                                    awaiting_model = true;
                                    timeout_retried = false;
                                }
                                Err(SafeCaptureError::PrivacyBlacklist(m)) => {
                                    trigger_privacy_pause!(m);
                                }
                                Err(SafeCaptureError::Failed(cap_err)) => {
                                    awaiting_model = false;
                                    tracing::warn!(task_id = task_id, error = %cap_err, "采屏受阻（疑似系统 UAC / 安全桌面），暂停并提示用户手动确认");
                                    update_subtitle(&app, &cfg, "检测到系统安全弹窗（如 UAC），请手动确认后继续…");
                                    let card_id = uuid::Uuid::new_v4().to_string();
                                    set_active_prompt!(card_id.clone(), PendingInteraction::ManualPause);
                                    let card = UserPromptCard {
                                        id: card_id,
                                        kind: "manual".to_string(),
                                        title: "检测到系统安全弹窗（如 UAC）".to_string(),
                                        detail: format!(
                                            "Windows 在 UAC 管理员提权弹窗或锁屏桌面期间禁止截屏（{cap_err}）。请先手动确认系统弹窗，完成后点击继续执行。"
                                        ),
                                        risk_level: "medium".to_string(),
                                        options: vec![
                                            UserPromptOption { id: "stop".to_string(), label: "停止任务".to_string(), style: "secondary".to_string() },
                                            UserPromptOption { id: "continue".to_string(), label: "已确认，继续执行".to_string(), style: "primary".to_string() },
                                        ],
                                    };
                                    let rt = agent
                                        .pause_with_prompt(task_id, "manual", card)
                                        .unwrap_or_else(|| agent.pause_manual(task_id, "检测到系统安全弹窗（如 UAC），请手动确认后继续"));
                                    show_pill_ext(&app, false);
                                    broadcast_runtime_state_ext(&app, &rt);
                                }
                                Err(_) => {
                                    awaiting_model = false;
                                }
                            }
                        }
                    }
                    Some(RunnerCommand::PromptResolved { id, choice, resolved_revision }) => {
                        // P0-01: verify prompt ID strictly matches current active_prompt
                        let Some(prompt) = active_prompt.as_ref() else {
                            continue;
                        };
                        if prompt.id != id {
                            tracing::warn!(
                                task_id = task_id,
                                expected = %prompt.id,
                                got = %id,
                                "忽略已过期或不匹配的 PromptResolved 事件"
                            );
                            continue;
                        }
                        let interaction = active_prompt.take().unwrap().kind;
                        if choice == "stop" {
                            let rt = agent.emergency_stop("用户在询问卡选择停止");
                            broadcast_runtime_state_ext(&app, &rt);
                            external_failure_cause = ExternalFailureCause::UserCancelled;
                            final_outcome = "stopped";
                            break 'main_loop;
                        }
                        // P1-01: ONLY PendingInteraction::UipiBlocked + active task + matching revision
                        // may trigger `restart_admin`; model-supplied `AskUser` options NEVER enter here!
                        if is_authorized_admin_restart_choice(&interaction, &choice) {
                            if !agent.is_active_task(task_id)
                                || agent.current_revision() != resolved_revision
                            {
                                continue;
                            }
                            match privilege::restart_as_admin() {
                                Ok(()) => {
                                    let rt = agent.emergency_stop("正在以管理员身份重启 LiteSkydive");
                                    broadcast_runtime_state_ext(&app, &rt);
                                    app.exit(0);
                                    external_failure_cause = ExternalFailureCause::UipiBlocked;
                                    final_outcome = "stopped";
                                    break 'main_loop;
                                }
                                Err(e) => {
                                    let rt = agent.fail_task(task_id, &format!("请求管理员重启失败: {e}"));
                                    broadcast_runtime_state_ext(&app, &rt);
                                    external_failure_cause = ExternalFailureCause::UipiBlocked;
                                    final_outcome = "failed";
                                    break 'main_loop;
                                }
                            }
                        }

                        // P1-01: if WS disconnected while paused, handle approval/grant then rebuild cleanly once
                        if disconnected_while_paused {
                            let rebuild_note = match interaction {
                                PendingInteraction::Privacy => {
                                    if choice == "allow_once" {
                                        allow_privacy_once.store(true, Ordering::Release);
                                    }
                                    "隐私暂停已解除且连接已重建，请基于当前最新画面继续执行任务。".to_string()
                                }
                                PendingInteraction::Budget(kind) => match kind {
                                    PendingBudgetKind::Cost(exceed) => {
                                        let new_lim = budget_guard.grant_extension(&exceed);
                                        let today_cny = telemetry::load_usage_stats().today_cost_cny;
                                        if let Some(other) = budget_guard.check_exceeded(total_cost_cny, today_cny) {
                                            pause_for_cost_exceed!(other, today_cny);
                                            continue;
                                        }
                                        format!("用户已批准提高费用上限至 ¥{new_lim:.2}，请基于最新画面继续完成任务。")
                                    }
                                    PendingBudgetKind::Steps => {
                                        max_steps = max_steps.saturating_add(15);
                                        "用户已批准追加 15 步预算，请基于最新画面继续完成任务。".to_string()
                                    }
                                },
                                PendingInteraction::VerifyNeedsUser(vf) => {
                                    if choice == "confirm_complete" {
                                        let rt = agent.finish_task(task_id, "completed", &vf.summary);
                                        broadcast_runtime_state_ext(&app, &rt);
                                        final_outcome = "completed";
                                        break 'main_loop;
                                    }
                                    last_verify_reject_reason = None;
                                    "用户确认任务尚未完成，请观察最新桌面画面继续补齐缺失步骤。".to_string()
                                }
                                PendingInteraction::HighRisk(hr) => {
                                    if choice == "approve" {
                                        format!("用户已批准刚才的高危操作（{}），但期间连接曾断开，请结合最新画面重新核实目标后再发起。", hr.action.short_label())
                                    } else {
                                        format!("用户拒绝了高危操作（{}），请改用安全替代方案。", hr.action.short_label())
                                    }
                                }
                                PendingInteraction::AskUser { .. } => {
                                    format!("用户已回复：{choice}。请结合最新桌面画面继续完成任务。")
                                }
                                _ => format!("原任务目标：{goal}。连接已恢复，请基于最新桌面画面继续执行。"),
                            };
                            unanswered_call_ids.clear();
                            let turn = alloc_turn!();
                            match rebuild_clean_session(&cfg, &agent, task_id, &goal, &format!("{}\n{}", steer_history, scratchpad), &session_bypassed_ids, session.clone(), &mut hot_stream, &priv_tx, &allow_privacy_once, rebuild_note, turn).await {
                                Ok((s, ev, hs)) => {
                                    session = s; events_rx = ev; hot_stream = hs;
                                    disconnected_while_paused = false;
                                    awaiting_model = true; timeout_retried = false;
                                }
                                Err(RebuildError::PrivacyBlacklist(m)) => {
                                    trigger_privacy_pause!(m);
                                }
                                Err(RebuildError::PrivacyShieldOrPaused) => {
                                    awaiting_model = false;
                                }
                                Err(RebuildError::Fatal(e)) => {
                                    let rt = agent.fail_task(task_id, &format!("恢复重连失败: {e}"));
                                    broadcast_runtime_state_ext(&app, &rt);
                                    final_outcome = "failed";
                                    break 'main_loop;
                                }
                            }
                            continue;
                        }

                        match interaction {
                            PendingInteraction::Privacy => {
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
                            PendingInteraction::Budget(bkind) => {
                                let resume_msg = match bkind {
                                    PendingBudgetKind::Cost(exceed) => {
                                        let new_lim = budget_guard.grant_extension(&exceed);
                                        // P1-05: re-check ALL budget limits (e.g. DailyCost after granting TaskCost!)
                                        let today_cny = telemetry::load_usage_stats().today_cost_cny;
                                        if let Some(other_exceed) =
                                            budget_guard.check_exceeded(total_cost_cny, today_cny)
                                        {
                                            pause_for_cost_exceed!(other_exceed, today_cny);
                                            continue;
                                        }
                                        match exceed {
                                            BudgetExceedKind::TaskCost { .. } => {
                                                format!("用户已批准临时提高单任务费用上限至 ¥{new_lim:.2}，请基于最新画面继续完成任务。")
                                            }
                                            BudgetExceedKind::DailyCost { .. } => {
                                                format!("用户已批准临时提高当日费用上限至 ¥{new_lim:.2}，请基于最新画面继续完成任务。")
                                            }
                                        }
                                    }
                                    PendingBudgetKind::Steps => {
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
                            PendingInteraction::HighRisk(hr) => {
                                if choice == "approve" {
                                    let snap_now = agent.snapshot();
                                    if !snap_now.active || snap_now.task_id != Some(task_id) || snap_now.privacy_shield {
                                        unanswered_call_ids.push(hr.call_id);
                                        flush_unanswered_outputs!();
                                        continue;
                                    }
                                    // P0-01: verify elapsed <= 15s, no external interruption or external click/key (same-window chat/tab switch),
                                    // immutable resolved_revision, AND original foreground HWND/title/UIA still match!
                                    let elapsed = hr.paused_at.elapsed();
                                    let interrupted_during_prompt =
                                        agent.interruption_seq() != hr.paused_interruption_seq
                                            || hook::global_external_input_epoch() != hr.paused_external_input_epoch
                                            || agent.current_revision() != resolved_revision;
                                    let cur_fg = uia::foreground_context();
                                    let cur_uia = match &hr.action {
                                        Action::Click { x, y, .. } if hr.target_uia.is_some() => {
                                            let (px, py) = input::normalized_to_physical(&monitor, *x, *y);
                                            tokio::task::spawn_blocking(move || uia::element_info_at_point(px, py))
                                                .await
                                                .ok()
                                                .flatten()
                                        }
                                        _ => None,
                                    };
                                    let target_unchanged = high_risk_target_still_matches(
                                        &hr,
                                        cur_fg.as_ref(),
                                        cur_uia.as_ref(),
                                    );

                                    if elapsed > Duration::from_secs(15)
                                        || interrupted_during_prompt
                                        || !target_unchanged
                                    {
                                        update_subtitle(&app, &cfg, "高危确认期间窗口/目标已变化或超时，正在请主控重新核实…");
                                        flush_unanswered_outputs!();
                                        let receipt = ToolReceipt {
                                            ok: false,
                                            code: "approved_but_stale".to_string(),
                                            detail: "用户已批准该高危操作，但等待期间超过 15 秒、发生中断或前台目标窗口/控件已变化，为防止误操作已取消本次旧坐标执行。请基于最新画面重新核实后再发起。".to_string(),
                                            latency_ms: 0,
                                            screen_changed: false,
                                        };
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
                                                    "用户已批准，但目标窗口或控件在确认期间已变化，请基于最新桌面截图重新核实目标后再执行。".to_string(),
                                                    turn,
                                                ).await;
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
                                    } else {
                                        // P0-01: pass immutable `resolved_revision` directly into execute_primitive!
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

                                        // P1-03: hide any open Answer Card before physical desktop input so it can never
                                        // physically intercept clicks or block WindowFromPoint underneath.
                                        if is_answer_card_visible_ext(&app) {
                                            hide_answer_card_for_action_ext(&app);
                                            tokio::time::sleep(Duration::from_millis(20)).await;
                                        }

                                        let outcome = execute_primitive(
                                            &hr.action,
                                            resolved_revision,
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

                                        // P1-02: if High-Risk approved execution hit Windows UIPI, pair the
                                        // blocked_uipi receipt cleanly and pause with the elevation card instead
                                        // of sending a contradictory "approved & executed" note!
                                        if outcome.receipt.code == "blocked_uipi" {
                                            external_failure_cause = ExternalFailureCause::UipiBlocked;
                                            flush_unanswered_outputs!();
                                            let _ = session
                                                .deliver_tool_outputs_only(vec![ToolResultPayload {
                                                    call_id: hr.call_id,
                                                    receipt_json: serde_json::to_string(&outcome.receipt)
                                                        .unwrap_or_default(),
                                                }])
                                                .await;
                                            pause_for_uipi_blocked!(outcome.receipt.detail);
                                            continue;
                                        }

                                        hot_stream.mark_action_burst();
                                        update_terminal_buffer(&hr.action, &mut terminal_input_buf, &mut last_terminal_hwnd);
                                        executed_physical_steps += 1;
                                        last_action_screen_changed = outcome.receipt.screen_changed;
                                        last_action_settled = outcome.settled;
                                        last_action_ok = outcome.receipt.ok;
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
                                            resolved_revision,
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
                                        if agent.current_revision() != resolved_revision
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
                                        awaiting_model = true;
                                        timeout_retried = false;
                                    }
                                } else {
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
                            PendingInteraction::VerifyNeedsUser(vf) => {
                                if choice == "confirm_complete" {
                                    let rt = agent.finish_task(task_id, "completed", &vf.summary);
                                    broadcast_runtime_state_ext(&app, &rt);
                                    final_outcome = "completed";
                                    break 'main_loop;
                                } else {
                                    last_verify_reject_reason = None;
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
                                    // P1-02: check task-level cost budget (e.g. if verification itself pushed cost over limit) before resuming!
                                    if let Some(exceed) =
                                        budget_guard.check_exceeded(total_cost_cny, latest_today_cost_cny)
                                    {
                                        let _ = session.deliver_tool_outputs_only(vec![payload]).await;
                                        pause_for_cost_exceed!(exceed, latest_today_cost_cny);
                                        continue;
                                    }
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
                            PendingInteraction::ContentFilter | PendingInteraction::Timeout => {
                                let is_timeout = matches!(interaction, PendingInteraction::Timeout);
                                let note = if is_timeout {
                                    format!("原任务目标：{goal}。连接已重置恢复，请基于最新桌面画面与已完成进度继续执行。")
                                } else {
                                    "用户已手动处理敏感步骤，请基于最新桌面画面继续执行任务。".to_string()
                                };
                                let turn = alloc_turn!();
                                match rebuild_clean_session(&cfg, &agent, task_id, &goal, &format!("{}\n{}", steer_history, scratchpad), &session_bypassed_ids, session.clone(), &mut hot_stream, &priv_tx, &allow_privacy_once, note, turn).await {
                                    Ok((s, ev, hs)) => {
                                        session = s; events_rx = ev; hot_stream = hs;
                                        awaiting_model = true; timeout_retried = false;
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
                            PendingInteraction::ManualPause | PendingInteraction::UipiBlocked => {
                                flush_unanswered_outputs!();
                                tokio::time::sleep(Duration::from_millis(80)).await;
                                let resume_prompt = if matches!(interaction, PendingInteraction::UipiBlocked) {
                                    "用户已手动操作管理员窗口并选择继续：请观察最新桌面画面，判断目标是否已达成或继续下一步。".to_string()
                                } else {
                                    "继续执行原任务：请观察最新桌面画面，调用下一个工具。".to_string()
                                };
                                match capture_safe_jpeg_bytes(&cfg, &agent, allow_privacy_once.load(Ordering::Acquire), task_id).await {
                                    Ok(jpg) => {
                                        let b64 = BASE64.encode(&jpg);
                                        let _ = session.push_frame(b64, true).await;
                                        let turn = alloc_turn!();
                                        let _ = session.send_user_text(
                                            resume_prompt,
                                            true,
                                            turn,
                                        ).await;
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
                            PendingInteraction::AskUser { call_id } => {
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
                    }
                }
            }

            Some(matched) = priv_rx.recv() => {
                if !matches!(active_prompt.as_ref().map(|p| &p.kind), Some(PendingInteraction::Privacy)) {
                    trigger_privacy_pause!(matched);
                }
            }

            ev = tokio::time::timeout_at(effective_deadline.into(), events_rx.recv()), if !disconnected_while_paused => {
                match ev {
                    Err(_elapsed) => {
                        if !awaiting_model || agent.snapshot().pause_reason.is_some() {
                            continue;
                        }
                        if !timeout_retried {
                            tracing::warn!(task_id = task_id, first_event = first_event_received, "模型回合触发超时截止，重建干净会话恢复");
                            timeout_retried = true;
                            update_subtitle(&app, &cfg, "当前回合响应超时，正在重建干净会话恢复…");
                            let notes = format!("{}\n{}", steer_history, scratchpad);
                            let turn = alloc_turn!();
                            match rebuild_clean_session(&cfg, &agent, task_id, &goal, &notes, &session_bypassed_ids, session.clone(), &mut hot_stream, &priv_tx, &allow_privacy_once, format!("原任务目标：{goal}。请基于最新桌面画面和已完成进度，立即调用一个工具继续执行。"), turn).await {
                                Ok((s, ev, hs)) => {
                                    session = s; events_rx = ev; hot_stream = hs;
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
                        awaiting_model = false;
                        if let Some(card_id) = await_pause_on_timeout(&app, &agent, task_id).await {
                            set_active_prompt!(card_id, PendingInteraction::Timeout);
                        }
                    }

                    Ok(None) | Ok(Some(SessionEvent::StreamClosed(_))) => {
                        let reason = match ev {
                            Ok(Some(SessionEvent::StreamClosed(r))) => r,
                            _ => "通道已关闭".to_string(),
                        };
                        tracing::warn!("ModelSession stream closed: {reason}");
                        let snap = agent.snapshot();
                        // P1-01: if disconnected while paused / waiting on user prompt, DO NOT burn reconnect_attempts or fail task!
                        if snap.pause_reason.is_some() || snap.privacy_shield || active_prompt.is_some() {
                            tracing::info!(task_id = task_id, "暂停态发生连接断开，挂起等待恢复时一次性重建（不消耗重连配额）");
                            hot_stream.stop();
                            let _ = session.close().await;
                            disconnected_while_paused = true;
                            awaiting_model = false;
                            continue;
                        }
                        if reconnect_attempts < 2 && agent.is_active_task(task_id) {
                            reconnect_attempts += 1;
                            update_subtitle(&app, &cfg, &format!("连接断开（{reason}），正在自动重连（第 {reconnect_attempts} 次）…"));
                            let turn = alloc_turn!();
                            match rebuild_clean_session(&cfg, &agent, task_id, &goal, &format!("{}\n{}", steer_history, scratchpad), &session_bypassed_ids, session.clone(), &mut hot_stream, &priv_tx, &allow_privacy_once, "连接已恢复，请基于最新提交的桌面画面和任务进度继续执行原任务。".to_string(), turn).await {
                                Ok((s, ev, hs)) => {
                                    session = s; events_rx = ev; hot_stream = hs;
                                    awaiting_model = true; timeout_retried = false;
                                }
                                Err(RebuildError::PrivacyBlacklist(m)) => {
                                    trigger_privacy_pause!(m);
                                }
                                Err(RebuildError::PrivacyShieldOrPaused) => {
                                    disconnected_while_paused = true;
                                    awaiting_model = false;
                                }
                                Err(RebuildError::Fatal(e)) => {
                                    external_failure_cause = ExternalFailureCause::NetworkError;
                                    let rt = agent.fail_task(task_id, &format!("自动重连失败: {e}"));
                                    broadcast_runtime_state_ext(&app, &rt);
                                    final_outcome = "failed";
                                    break 'main_loop;
                                }
                            }
                        } else {
                            external_failure_cause = ExternalFailureCause::NetworkError;
                            let rt = agent.fail_task(task_id, &format!("连接已关闭且重连失败: {reason}"));
                            broadcast_runtime_state_ext(&app, &rt);
                            final_outcome = "failed";
                            break 'main_loop;
                        }
                    }

                    Ok(Some(SessionEvent::RecoverableError(err_msg))) => {
                        let is_desync = {
                            let m = err_msg.to_ascii_lowercase();
                            m.contains("queue overflow")
                                || m.contains("already has an active response")
                                || m.contains("committing input audio")
                                || m.contains("response.cancel 超时")
                                || m.contains("status=incomplete")
                        };
                        let rt_snap = agent.snapshot();
                        if rt_snap.pause_reason.is_some() || rt_snap.privacy_shield || !rt_snap.active {
                            if is_desync {
                                // P1-01 / §6.1: mark desynced paused session for clean rebuild on next resume
                                tracing::warn!(error = %err_msg, "暂停态收到会话失步信号，标记恢复时重建干净会话");
                                hot_stream.stop();
                                let _ = session.close().await;
                                disconnected_while_paused = true;
                            } else {
                                tracing::info!(error = %err_msg, "任务处于暂停态，忽略打断产生的服务端回报错误");
                            }
                            continue;
                        }
                        tracing::warn!("Recoverable ModelSession error (active): {err_msg}");
                        consecutive_recoverable_errors += 1;
                        let limit = if is_desync { 3 } else { 2 };
                        if consecutive_recoverable_errors <= limit && desync_rebuild_count < 4 {
                            desync_rebuild_count += 1;
                            update_subtitle(&app, &cfg, "正在同步模型会话状态并继续…");
                            let notes = format!("{}\n{}", steer_history, scratchpad);
                            let turn = alloc_turn!();
                            match rebuild_clean_session(&cfg, &agent, task_id, &goal, &notes, &session_bypassed_ids, session.clone(), &mut hot_stream, &priv_tx, &allow_privacy_once, format!("原任务目标：{goal}。请结合上述已完成步骤记录和最新桌面画面，直接执行下一步操作。"), turn).await {
                                Ok((s, ev, hs)) => {
                                    session = s; events_rx = ev; hot_stream = hs;
                                    awaiting_model = true; timeout_retried = false;
                                    continue;
                                }
                                Err(RebuildError::PrivacyBlacklist(m)) => {
                                    trigger_privacy_pause!(m);
                                    continue;
                                }
                                Err(RebuildError::PrivacyShieldOrPaused) => {
                                    disconnected_while_paused = true;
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
                        set_active_prompt!(card_id.clone(), PendingInteraction::ManualPause);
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
                        show_pill_ext(&app, false);
                        broadcast_runtime_state_ext(&app, &rt);
                    }

                    Ok(Some(SessionEvent::Subtitle(sub))) => {
                        // P1-07: mark first event received, but NEVER reset `timeout_retried` or extend `turn_hard_deadline`!
                        first_event_received = true;
                        update_subtitle(&app, &cfg, &sub);
                    }

                    Ok(Some(SessionEvent::TurnProgress { turn })) => {
                        // P1-05: real server-side progress (e.g. MiniCPM `response.unit.started`)
                        // marks first_event_received for the active turn without extending hard deadline.
                        if turn == Some(active_turn) {
                            first_event_received = true;
                        }
                    }

                    Ok(Some(SessionEvent::Usage(u))) => {
                        let today_cny = record_usage_only!(
                            &cfg.controller_provider,
                            &cfg.controller_model,
                            u
                        );
                        if active_prompt.is_none() && agent.snapshot().pause_reason.is_none() {
                            if let Some(exceed) =
                                budget_guard.check_exceeded(total_cost_cny, today_cny)
                            {
                                pause_for_cost_exceed!(exceed, today_cny);
                            }
                        }
                    }

                    Ok(Some(SessionEvent::ContentFiltered { detail })) => {
                        let _ = session.interrupt().await;
                        awaiting_model = false;
                        let card_id = uuid::Uuid::new_v4().to_string();
                        set_active_prompt!(card_id.clone(), PendingInteraction::ContentFilter);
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

                    Ok(Some(SessionEvent::MalformedAction { call_id, name, error, sibling_call_ids, turn, usage })) => {
                        if let Some(u) = usage {
                            let _ = record_usage_only!(&cfg.controller_provider, &cfg.controller_model, u);
                        }
                        if is_stale_turn(turn, active_turn, agent.current_revision()) {
                            unanswered_call_ids.push(call_id);
                            unanswered_call_ids.extend(sibling_call_ids);
                            flush_unanswered_outputs!();
                            continue;
                        }
                        // P1-02: check cost budget before starting a malformed-retry turn
                        if let Some(exceed) =
                            budget_guard.check_exceeded(total_cost_cny, latest_today_cost_cny)
                        {
                            unanswered_call_ids.push(call_id);
                            unanswered_call_ids.extend(sibling_call_ids);
                            flush_unanswered_outputs!();
                            pause_for_cost_exceed!(exceed, latest_today_cost_cny);
                            continue;
                        }
                        total_model_turns += 1;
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

                    Ok(Some(SessionEvent::ToolCallsBatch { calls, model_note, turn, usage })) => {
                        // P1-05: account atomic usage BEFORE deciding execution (eliminates Usage vs ToolCallsBatch race!)
                        let atomic_today_cny = usage.map(|u| {
                            record_usage_only!(&cfg.controller_provider, &cfg.controller_model, u)
                        });

                        tracing::info!(
                            task_id = task_id,
                            count = calls.len(),
                            labels = ?calls.iter().map(|c| c.action.short_label()).collect::<Vec<_>>(),
                            turn = ?turn,
                            curr_rev = agent.current_revision(),
                            active_turn_id = active_turn.turn_id,
                            pause = ?agent.snapshot().pause_reason,
                            "收到模型工具调用批次"
                        );

                        // P0-01 / P0-04: STRICT TURN-IDENTITY FENCE — reject BOTH stale turns AND unbound `None` turns!
                        if is_stale_turn(turn, active_turn, agent.current_revision()) {
                            tracing::warn!(
                                task_id = task_id,
                                event_turn = ?turn,
                                curr_rev = agent.current_revision(),
                                active_turn = active_turn.turn_id,
                                "拦截过期或未绑定回合身份的 ToolCallsBatch，补取消回执并零物理执行"
                            );
                            for c in calls {
                                unanswered_call_ids.push(c.call_id);
                            }
                            flush_unanswered_outputs!();
                            // If turn was completely unbound while we were awaiting a response, rebuild cleanly
                            if turn.is_none() && awaiting_model && agent.snapshot().pause_reason.is_none() {
                                let rebuild_turn = alloc_turn!();
                                if let Ok((s, ev, hs)) = rebuild_clean_session(&cfg, &agent, task_id, &goal, &format!("{}\n{}", steer_history, scratchpad), &session_bypassed_ids, session.clone(), &mut hot_stream, &priv_tx, &allow_privacy_once, "检测到协议回合身份失步，已重建干净会话，请基于最新桌面画面继续执行。".to_string(), rebuild_turn).await {
                                    session = s; events_rx = ev; hot_stream = hs;
                                }
                            }
                            continue;
                        }

                        // Guaranteed `Some(bound_turn)` after passing `is_stale_turn`
                        let bound_turn = turn.unwrap();
                        let expected_rev = bound_turn.revision;
                        total_model_turns += 1;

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

                        // P1-05: check cost budget atomically right here so all `calls` are settled cleanly before pausing!
                        if let Some(today_cny) = atomic_today_cny {
                            if let Some(exceed) =
                                budget_guard.check_exceeded(total_cost_cny, today_cny)
                            {
                                for c in calls {
                                    unanswered_call_ids.push(c.call_id);
                                }
                                flush_unanswered_outputs!();
                                pause_for_cost_exceed!(exceed, today_cny);
                                continue;
                            }
                        }

                        // P1-04: hard cap on both executed steps AND total model turns (blocks infinite unknown-price consult loops!)
                        if step_num >= max_steps || total_model_turns > max_steps.saturating_add(10) {
                            for c in &calls {
                                unanswered_call_ids.push(c.call_id.clone());
                            }
                            flush_unanswered_outputs!();
                            let _ = session.interrupt().await;
                            awaiting_model = false;
                            let card_id = uuid::Uuid::new_v4().to_string();
                            set_active_prompt!(
                                card_id.clone(),
                                PendingInteraction::Budget(PendingBudgetKind::Steps)
                            );
                            let card = UserPromptCard {
                                id: card_id,
                                kind: "budget".to_string(),
                                title: format!("已达到单任务步数/回合上限（{step_num} 步 / {total_model_turns} 回合）"),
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

                        let mut tool_results: Vec<ToolResultPayload> = Vec::new();
                        let mut last_roi_b64: Option<String> = None;
                        let mut last_post_action_jpg: Option<Vec<u8>> = None;
                        let mut aborted_batch = false;
                        let mut stagnation_reason: Option<String> = None;
                        let mut extra_next_turn_note: Option<String> = None;
                        let mut privacy_hit_in_batch: Option<String> = None;
                        let mut planner_today_cny_to_check: Option<f64> = None;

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

                            // ---- Action::Finish (with Conditional Completion Verification, P0-05) ----
                            if let Action::Finish {
                                status,
                                summary,
                                display_mode,
                                font_color,
                                keep_content,
                            } = &call.action
                            {
                                let status = status.clone();
                                let summary = summary.clone();
                                let display_mode = display_mode.clone();
                                let font_color = font_color.clone();
                                let keep_content = *keep_content;

                                // P0-01: strictly decouple Answer Card display from Completion Verification.
                                // Multi-step tasks (`executed_physical_steps > 0`) and previously rejected
                                // tasks (`verify_reject_count > 0`) NEVER bypass Verifier via `keep_content`
                                // or `display_mode="card"`.
                                let answer_visible_now = is_answer_card_visible_ext(&app);
                                let finish_policy = classify_finish_policy(
                                    &status,
                                    executed_physical_steps,
                                    verify_reject_count,
                                    !steer_history.trim().is_empty(),
                                    display_mode.as_deref(),
                                    font_color.as_deref(),
                                    keep_content,
                                    &goal,
                                    answer_visible_now,
                                );

                                // P0-05 (DESIGN.md §4.2): after 2 failed verifications, 3rd finish claim MUST ask user!
                                if status == "completed"
                                    && !finish_policy.skip_verify
                                    && cfg.planner_enabled
                                    && verify_reject_count >= MAX_VERIFY_REJECTS
                                {
                                    if !tool_results.is_empty() {
                                        let _ = session.deliver_tool_outputs_only(std::mem::take(&mut tool_results)).await;
                                    }
                                    for rem in calls_iter {
                                        unanswered_call_ids.push(rem.call_id);
                                    }
                                    pause_for_verify_user!(
                                        call.call_id,
                                        summary,
                                        format!("已连续 {verify_reject_count} 次未通过自动完成核验，为避免假完成或死循环，请人工确认是否已真正达成")
                                    );
                                    aborted_batch = true;
                                    break;
                                }

                                let need_verify = if finish_policy.skip_verify {
                                    // Pure zero-step inquiry or trusted recolor never mutates the desktop,
                                    // so skip the 7s desktop-diff Verifier for instant display.
                                    false
                                } else {
                                    should_verify_completion(
                                        &status,
                                        step_num,
                                        privacy_touched,
                                        last_action_screen_changed,
                                        last_action_settled,
                                        last_action_ok,
                                        cfg.planner_enabled,
                                        verify_reject_count,
                                    )
                                };

                                if !need_verify {
                                    final_outcome = if status == "blocked" { "blocked" } else { "completed" };
                                    let guarded_summary = guard_unapplied_font_color_summary(
                                        final_outcome,
                                        &goal,
                                        &summary,
                                        finish_policy.open_answer_card,
                                        font_color.as_deref(),
                                        true,
                                    );
                                    trace.record_step(
                                        step_num + 1,
                                        expected_rev,
                                        call.reason.clone(),
                                        call.action.clone(),
                                        "allowed".to_string(),
                                        ToolReceipt {
                                            ok: true,
                                            code: final_outcome.to_string(),
                                            detail: guarded_summary.clone(),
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
                                    let mut persist_warn: Option<String> = None;
                                    if finish_policy.open_answer_card {
                                        if let Err(e) = show_answer_card_ext(
                                            &app,
                                            &goal,
                                            &summary,
                                            font_color.as_deref(),
                                            finish_policy.preserve_existing_content,
                                        ) {
                                            persist_warn = Some(e);
                                        }
                                    }
                                    let pill_status = if let Some(w) = persist_warn {
                                        format!("已更新显示（但颜色配置保存失败：{w}）")
                                    } else if finish_policy.open_answer_card
                                        && !finish_policy.preserve_existing_content
                                    {
                                        "已在屏幕显示回答".to_string()
                                    } else {
                                        guarded_summary.clone()
                                    };
                                    let rt = agent.finish_task(task_id, final_outcome, &pill_status);
                                    final_summary_text = guarded_summary;
                                    broadcast_runtime_state_ext(&app, &rt);
                                    break 'main_loop;
                                }

                                // Conditional verification via Planner (P1-06: full capture + Planner inside interruptible future)
                                if let Some(rt) = agent.set_planner_wait(task_id, Some("正在复核任务完成状态…".to_string())) {
                                    broadcast_runtime_state_ext(&app, &rt);
                                }
                                update_subtitle(&app, &cfg, "正在复核任务完成状态…");

                                let settle_ok = run_interruptible_future(
                                    &agent,
                                    task_id,
                                    expected_rev,
                                    tokio::time::sleep(Duration::from_millis(450)),
                                )
                                .await
                                .is_some();

                                if !settle_ok || agent.current_revision() != expected_rev || !agent.is_active_task(task_id) {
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

                                let cap_res = run_interruptible_future(
                                    &agent,
                                    task_id,
                                    expected_rev,
                                    capture_safe_jpeg_bytes(
                                        &cfg,
                                        &agent,
                                        allow_privacy_once.load(Ordering::Acquire),
                                        task_id,
                                    ),
                                )
                                .await;

                                let fresh_jpg = match cap_res {
                                    None => {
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
                                    Some(Ok(j)) => Some(j),
                                    Some(Err(SafeCaptureError::PrivacyBlacklist(m))) => {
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
                                    Some(Err(SafeCaptureError::PrivacyShield | SafeCaptureError::Inactive)) => {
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
                                    Some(Err(SafeCaptureError::Failed(_))) => None,
                                };

                                // P0-03: verify privacy gate right before building PlannerContext (protects foreground_title too)
                                if let Err(pe) = check_privacy_gate(&cfg, &agent, allow_privacy_once.load(Ordering::Acquire), task_id) {
                                    if let Some(rt) = agent.set_planner_wait(task_id, None) {
                                        broadcast_runtime_state_ext(&app, &rt);
                                    }
                                    unanswered_call_ids.push(call.call_id);
                                    for rem in calls_iter {
                                        unanswered_call_ids.push(rem.call_id);
                                    }
                                    if let SafeCaptureError::PrivacyBlacklist(m) = pe {
                                        privacy_hit_in_batch = Some(m);
                                    }
                                    aborted_batch = true;
                                    break;
                                }

                                let fresh_b64 = fresh_jpg.as_deref().map(|j| BASE64.encode(j));
                                // Completion Verifier MUST stay independent — NEVER inject historical memory OR Planner advice (P1-05)
                                let pctx = build_planner_context(
                                    &goal,
                                    &steer_history,
                                    &factual_scratchpad,
                                    &recent_step_summaries,
                                    "请核验任务是否已完成",
                                    fresh_b64,
                                    String::new(),
                                );

                                let verify_outcome = run_interruptible_future(
                                    &agent,
                                    task_id,
                                    expected_rev,
                                    planner::verify_completion(&cfg, &pctx, &summary, Some(&privacy_shield_flag)),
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
                                        let today = record_usage_only!(
                                            "planner",
                                            &cfg.planner_provider,
                                            &cfg.planner_model,
                                            u
                                        );
                                        planner_today_cny_to_check = Some(today);
                                    }
                                    if let Some(ref vr) = vo.data {
                                        tracing::info!(
                                            task_id = task_id,
                                            verdict = ?vr.verdict,
                                            latency_ms = vo.latency_ms,
                                            used_vision = vo.used_vision,
                                            reason = %vr.reason,
                                            "完成核验 Planner 返回结果"
                                        );
                                    }
                                }

                                match decide_verify_outcome(
                                    verify_outcome.as_ref().and_then(|o| o.data.as_ref()),
                                    verify_reject_count,
                                    last_verify_reject_reason.as_deref(),
                                ) {
                                    VerifyDecision::Accept { verified } => {
                                        let final_summary = guard_unapplied_font_color_summary(
                                            "completed",
                                            &goal,
                                            &summary,
                                            false,
                                            font_color.as_deref(),
                                            verified,
                                        );
                                        final_outcome = "completed";
                                        trace.record_step(
                                            step_num + 1,
                                            expected_rev,
                                            call.reason.clone(),
                                            call.action.clone(),
                                            if verified { "verify_completed".to_string() } else { "verify_unavailable_accepted".to_string() },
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
                                        // If a zero-step verified Q&A returned display_mode="card" after verification,
                                        // still display it on the Answer Card (never applying untrusted font_color here).
                                        let show_verified_card = executed_physical_steps == 0
                                            && verified
                                            && display_mode.as_deref() == Some("card")
                                            && !looks_like_unparsed_recolor_attempt(&goal);
                                        if show_verified_card {
                                            let _ = show_answer_card_ext(
                                                &app,
                                                &goal,
                                                &final_summary,
                                                None,
                                                false,
                                            );
                                        }
                                        let pill_status = if show_verified_card {
                                            "已在屏幕显示回答".to_string()
                                        } else {
                                            final_summary.clone()
                                        };
                                        let rt = agent.finish_task(task_id, final_outcome, &pill_status);
                                        final_summary_text = final_summary.clone();
                                        broadcast_runtime_state_ext(&app, &rt);
                                        break 'main_loop;
                                    }
                                    VerifyDecision::RejectAndRetry {
                                        verdict_code,
                                        detail,
                                        reject_reason,
                                        new_reject_count,
                                    } => {
                                        verify_reject_count = new_reject_count;
                                        last_verify_reject_reason = Some(reject_reason);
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
                                        append_scratchpad(
                                            &mut factual_scratchpad,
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
                                        pause_for_verify_user!(call.call_id, summary, reason);
                                        aborted_batch = true;
                                        break;
                                    }
                                }
                            }

                            // ---- Action::ConsultPlanner (Controller主动咨询 Planner, P1-04 capped) ----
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

                                if planner_consult_count >= MAX_PLANNER_CONSULTS_PER_TASK {
                                    let receipt = ToolReceipt {
                                        ok: false,
                                        code: "planner_consult_limit".to_string(),
                                        detail: format!("本任务主动咨询规划模型次数已达上限（{MAX_PLANNER_CONSULTS_PER_TASK} 次），请直接基于当前画面操作或调用 ask_user/finish。"),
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

                                planner_consult_count += 1;
                                if let Some(rt) = agent.set_planner_wait(task_id, Some("正在咨询规划模型…".to_string())) {
                                    broadcast_runtime_state_ext(&app, &rt);
                                }
                                update_subtitle(&app, &cfg, "正在咨询规划模型…");

                                let cap_res = run_interruptible_future(
                                    &agent,
                                    task_id,
                                    expected_rev,
                                    capture_safe_jpeg_bytes(
                                        &cfg,
                                        &agent,
                                        allow_privacy_once.load(Ordering::Acquire),
                                        task_id,
                                    ),
                                )
                                .await;

                                let fresh_jpg = match cap_res {
                                    None => {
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
                                    Some(Ok(j)) => Some(j),
                                    Some(Err(SafeCaptureError::PrivacyBlacklist(m))) => {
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
                                    Some(Err(SafeCaptureError::PrivacyShield | SafeCaptureError::Inactive)) => {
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
                                    Some(Err(SafeCaptureError::Failed(_))) => None,
                                };

                                if let Err(pe) = check_privacy_gate(&cfg, &agent, allow_privacy_once.load(Ordering::Acquire), task_id) {
                                    if let Some(rt) = agent.set_planner_wait(task_id, None) {
                                        broadcast_runtime_state_ext(&app, &rt);
                                    }
                                    unanswered_call_ids.push(call.call_id);
                                    for rem in calls_iter {
                                        unanswered_call_ids.push(rem.call_id);
                                    }
                                    if let SafeCaptureError::PrivacyBlacklist(m) = pe {
                                        privacy_hit_in_batch = Some(m);
                                    }
                                    aborted_batch = true;
                                    break;
                                }

                                let fresh_b64 = fresh_jpg.as_deref().map(|j| BASE64.encode(j));
                                let planner_mem_res = load_and_recall_tier2(
                                    &goal,
                                    &session_bypassed_ids,
                                    PlannerRecallMode::Planning,
                                );
                                // P1-06: register surfaced Candidate/Demoted refs separately so arbitrary clicks don't auto-promote them
                                let now_ref = memory::now_ms();
                                for r in planner_mem_res.surfaced_refs {
                                    candidate_memory_ids.insert(r.memory_id.clone());
                                    memory_usage_map.entry(r.memory_id.clone()).or_insert_with(|| MemoryUsageRecord {
                                        memory_id: r.memory_id,
                                        scope: r.scope,
                                        app_key: r.app_key,
                                        injected_at: now_ref,
                                        matched_steps: Vec::new(),
                                        outcome: "injected".to_string(),
                                    });
                                }
                                let pctx = build_planner_context(
                                    &goal,
                                    &steer_history,
                                    &scratchpad,
                                    &recent_step_summaries,
                                    question,
                                    fresh_b64,
                                    planner_mem_res.prompt_text,
                                );

                                let consult_res = run_interruptible_future(
                                    &agent,
                                    task_id,
                                    expected_rev,
                                    planner::consult_planner(&cfg, &pctx, Some(&privacy_shield_flag)),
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
                                            let today = record_usage_only!(
                                                "planner",
                                                &cfg.planner_provider,
                                                &cfg.planner_model,
                                                u
                                            );
                                            planner_today_cny_to_check = Some(today);
                                        }
                                        if let Some(advice) = out.data {
                                            let formatted = advice.format_for_controller();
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
                                        } else {
                                            ToolReceipt {
                                                ok: false,
                                                code: "planner_parse_failed".to_string(),
                                                detail: "规划模型返回格式无法解析，请直接结合当前最新桌面画面自行决策。".to_string(),
                                                latency_ms: out.latency_ms,
                                                screen_changed: false,
                                            }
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
                                set_active_prompt!(
                                    card_id.clone(),
                                    PendingInteraction::AskUser {
                                        call_id: call.call_id.clone()
                                    }
                                );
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

                            // ---- Dual-Signal High-Risk Action Guard BEFORE physical execution (P0-01, P0-02) ----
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
                                let uia_outcome = match &call.action {
                                    Action::Click { x, y, .. } => {
                                        let (px, py) = input::normalized_to_physical(&monitor, *x, *y);
                                        tokio::task::spawn_blocking(move || uia::query_element_at_point(px, py))
                                            .await
                                            .unwrap_or(UiaQueryOutcome::Unavailable)
                                    }
                                    _ => UiaQueryOutcome::Empty,
                                };
                                if let Some(hit) = evaluate_high_risk(
                                    &call.action,
                                    &cfg,
                                    fg.as_ref(),
                                    &uia_outcome,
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

                                    if agent.is_active_task(task_id) {
                                        if let Some(gen) = show_high_risk_overlay(&app, &cfg, &monitor, &call.action, &hit) {
                                            my_overlay_gen = Some(gen);
                                        }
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
                                        let paused_ext_epoch = hook::global_external_input_epoch();
                                        set_active_prompt!(
                                            card_id,
                                            PendingInteraction::HighRisk(PendingHighRisk {
                                                call_id: call.call_id,
                                                action: call.action,
                                                reason: call.reason,
                                                hit,
                                                paused_at: Instant::now(),
                                                paused_revision: paused_rev,
                                                paused_interruption_seq: paused_iseq,
                                                paused_external_input_epoch: paused_ext_epoch,
                                                target_hwnd: fg.as_ref().map(|f| f.hwnd),
                                                target_exe: fg.as_ref().map(|f| f.exe_name.clone()).unwrap_or_default(),
                                                target_title: fg.as_ref().map(|f| f.title.clone()).unwrap_or_default(),
                                                target_uia: uia_outcome.as_info().cloned(),
                                                model_note: model_note.clone(),
                                            })
                                        );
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

                            // P1-03: before physical desktop manipulation, hide any open Answer Card
                            // (preserving its content in memory) so it never intercepts clicks or WindowFromPoint.
                            if matches!(
                                call.action,
                                Action::Click { .. }
                                    | Action::Move { .. }
                                    | Action::Drag { .. }
                                    | Action::Scroll { .. }
                                    | Action::TypeText { .. }
                                    | Action::PressKey { .. }
                            ) && is_answer_card_visible_ext(&app)
                            {
                                hide_answer_card_for_action_ext(&app);
                                tokio::time::sleep(Duration::from_millis(20)).await;
                            }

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

                            let is_uipi_blocked = outcome.receipt.code == "blocked_uipi";
                            if is_uipi_blocked {
                                external_failure_cause = ExternalFailureCause::UipiBlocked;
                            }

                            // M4.2/M4.4: record sanitized step & attribute genuine memory adoption
                            let fg_after = uia::foreground_context();
                            let step_app = fg_after
                                .as_ref()
                                .map(|f| normalize_app_label(&f.exe_name, &f.title))
                                .unwrap_or_default();
                            if !step_app.is_empty() && step_app != "Desktop" {
                                involved_apps_set.insert(step_app.clone());
                            }
                            let (act_kind, act_summary) = sanitize_action(&call.action);
                            let safe_reason = sanitize_step_reason(&call.action, &call.reason);
                            if sanitized_steps.len() < 50 {
                                sanitized_steps.push(SanitizedStep {
                                    step: step_num,
                                    app: step_app.clone(),
                                    action_kind: act_kind,
                                    action_summary: act_summary,
                                    reason: safe_reason,
                                    guard_verdict: outcome.guard_verdict.clone(),
                                    receipt_code: outcome.receipt.code.clone(),
                                    screen_changed: outcome.receipt.screen_changed,
                                });
                            }
                            if outcome.receipt.ok && outcome.receipt.screen_changed {
                                for (mid, rec) in memory_usage_map.iter_mut() {
                                    if session_bypassed_ids.contains(mid) {
                                        continue;
                                    }
                                    // P1-06: global preferences and Planner-surfaced unverified candidates MUST NOT
                                    // be marked adopted merely on arbitrary screen_changed clicks — otherwise a global
                                    // preference (e.g. "default Edge") falsely suppresses first-time Excel learning!
                                    if rec.scope == "preference" || candidate_memory_ids.contains(mid) {
                                        continue;
                                    }
                                    let app_matches = !rec.app_key.is_empty()
                                        && !step_app.is_empty()
                                        && (rec.app_key.eq_ignore_ascii_case(&step_app)
                                            || step_app.to_lowercase().contains(&rec.app_key.to_lowercase()));
                                    if app_matches {
                                        rec.matched_steps.push(step_num);
                                        rec.outcome = "adopted".to_string();
                                        adopted_memory_ids.insert(mid.clone());
                                        verified_app_memory_adopted = true;
                                    }
                                }
                            }

                            if !matches!(call.action, Action::Wait { .. } | Action::RequestZoom { .. }) {
                                executed_physical_steps += 1;
                                last_action_screen_changed = outcome.receipt.screen_changed;
                                last_action_settled = outcome.settled;
                                last_action_ok = outcome.receipt.ok;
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
                            append_scratchpad(&mut factual_scratchpad, &summary_line);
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

                            if is_uipi_blocked {
                                // Deliver the blocked_uipi tool receipt cleanly so function-call
                                // history stays paired, then pause with the dedicated UipiBlocked card.
                                for rem in calls_iter {
                                    unanswered_call_ids.push(rem.call_id);
                                }
                                if !tool_results.is_empty() {
                                    let _ = session
                                        .deliver_tool_outputs_only(std::mem::take(&mut tool_results))
                                        .await;
                                }
                                pause_for_uipi_blocked!(outcome.receipt.detail);
                                aborted_batch = true;
                                break;
                            }

                            last_roi_b64 = outcome.roi_image_b64;
                            last_post_action_jpg = outcome.frame_after_jpeg;

                            if agent.current_revision() != expected_rev {
                                for rem in calls_iter {
                                    unanswered_call_ids.push(rem.call_id);
                                }
                                aborted_batch = true;
                                break;
                            }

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

                        if active_prompt.is_some()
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

                        // ---- Two-level Session Bypass + Engineering-layer Stagnation Auto-Planner Rescue ----
                        let mut planner_rescue_note: Option<String> = None;
                        if let Some(stag_reason) = stagnation_reason {
                            stagnation_events = stagnation_events.saturating_add(1);

                            // M4.4 + P1-06: Two-level Session Bypass scoped strictly to the CURRENT foreground app
                            // so unrelated apps' memories recalled earlier in the task are NEVER falsely bypassed/penalized!
                            let cur_fg_app = uia::foreground_context()
                                .map(|f| normalize_app_label(&f.exe_name, &f.title))
                                .unwrap_or_default();
                            let active_exp_ids: Vec<String> = memory_usage_map
                                .values()
                                .filter(|r| {
                                    r.scope != "preference"
                                        && !session_bypassed_ids.contains(&r.memory_id)
                                        && !cur_fg_app.is_empty()
                                        && !r.app_key.is_empty()
                                        && (r.app_key.eq_ignore_ascii_case(&cur_fg_app)
                                            || cur_fg_app.to_lowercase().contains(&r.app_key.to_lowercase()))
                                })
                                .map(|r| r.memory_id.clone())
                                .collect();
                            let mut bypass_note_prefix = String::new();
                            if !bypass_level1_triggered && !active_exp_ids.is_empty() {
                                bypass_level1_triggered = true;
                                for id in active_exp_ids {
                                    session_bypassed_ids.insert(id.clone());
                                    if let Some(rec) = memory_usage_map.get_mut(&id) {
                                        rec.outcome = "bypassed".to_string();
                                    }
                                }
                                append_scratchpad(
                                    &mut scratchpad,
                                    "- 已屏蔽本局旧应用经验（Session Bypass L1），改按实时画面探索",
                                );
                                bypass_note_prefix = "【旧经验已停用（Session Bypass）】此前参考的历史经验可能已随软件界面变化失效，请忽略历史操作路径，完全以当前最新桌面画面重新探索。\n".to_string();
                            } else if bypass_level1_triggered && !bypass_level2_rebuilt {
                                // Level 2: flush stale memory context completely via clean session rebuild
                                bypass_level2_rebuilt = true;
                                if !tool_results.is_empty() {
                                    let _ = session.deliver_tool_outputs_only(std::mem::take(&mut tool_results)).await;
                                }
                                flush_unanswered_outputs!();
                                stagnation.reset_counters();
                                update_subtitle(&app, &cfg, "旧经验持续无效，正在清理会话上下文重新探索…");
                                let turn = alloc_turn!();
                                match rebuild_clean_session(
                                    &cfg,
                                    &agent,
                                    task_id,
                                    &goal,
                                    &format!("{}\n{}", steer_history, scratchpad),
                                    &session_bypassed_ids,
                                    session.clone(),
                                    &mut hot_stream,
                                    &priv_tx,
                                    &allow_privacy_once,
                                    format!("此前历史经验已失效并彻底移出上下文。当前目标：{goal}。请完全基于最新桌面画面尝试全新路径。"),
                                    turn,
                                )
                                .await
                                {
                                    Ok((s, ev, hs)) => {
                                        session = s;
                                        events_rx = ev;
                                        hot_stream = hs;
                                        awaiting_model = true;
                                        timeout_retried = false;
                                        continue;
                                    }
                                    Err(RebuildError::PrivacyBlacklist(m)) => {
                                        disconnected_while_paused = true;
                                        trigger_privacy_pause!(m);
                                        continue;
                                    }
                                    Err(RebuildError::PrivacyShieldOrPaused) => {
                                        disconnected_while_paused = true;
                                        awaiting_model = false;
                                        continue;
                                    }
                                    Err(RebuildError::Fatal(e)) => {
                                        // P1-04: old session is already closed! NEVER fall through and write to it!
                                        tracing::warn!("Session Bypass L2 重建失败，暂停等待用户重试: {e}");
                                        external_failure_cause = ExternalFailureCause::NetworkError;
                                        disconnected_while_paused = true;
                                        awaiting_model = false;
                                        let card_id = uuid::Uuid::new_v4().to_string();
                                        set_active_prompt!(card_id.clone(), PendingInteraction::Timeout);
                                        let card = UserPromptCard {
                                            id: card_id,
                                            kind: "ask_user".to_string(),
                                            title: "清理旧上下文重连失败".to_string(),
                                            detail: format!("{e} — 点击重试继续重新连接，或停止任务"),
                                            risk_level: "medium".to_string(),
                                            options: vec![
                                                UserPromptOption { id: "stop".to_string(), label: "停止任务".to_string(), style: "secondary".to_string() },
                                                UserPromptOption { id: "continue".to_string(), label: "重试继续".to_string(), style: "primary".to_string() },
                                            ],
                                        };
                                        if let Some(rt) = agent.pause_with_prompt(task_id, "manual", card) {
                                            show_pill_ext(&app, false);
                                            broadcast_runtime_state_ext(&app, &rt);
                                        }
                                        continue;
                                    }
                                }
                            }

                            if cfg.planner_enabled && stagnation.can_auto_invoke_planner(step_num) {
                                // P0-03: check privacy BEFORE capturing or sending foreground_title to Planner!
                                match check_privacy_gate(&cfg, &agent, allow_privacy_once.load(Ordering::Acquire), task_id) {
                                    Err(SafeCaptureError::PrivacyBlacklist(m)) => {
                                        if !tool_results.is_empty() {
                                            let _ = session.deliver_tool_outputs_only(std::mem::take(&mut tool_results)).await;
                                        }
                                        flush_unanswered_outputs!();
                                        trigger_privacy_pause!(m);
                                        continue;
                                    }
                                    Err(_) => {
                                        if !tool_results.is_empty() {
                                            let _ = session.deliver_tool_outputs_only(std::mem::take(&mut tool_results)).await;
                                        }
                                        flush_unanswered_outputs!();
                                        awaiting_model = false;
                                        continue;
                                    }
                                    Ok(()) => {}
                                }

                                if let Some(rt) = agent.set_planner_wait(
                                    task_id,
                                    Some("正在咨询规划模型破局…".to_string()),
                                ) {
                                    broadcast_runtime_state_ext(&app, &rt);
                                }
                                update_subtitle(&app, &cfg, "正在咨询规划模型破局…");

                                let rescue_jpg = match last_post_action_jpg.clone() {
                                    Some(j) => Some(j),
                                    None => match run_interruptible_future(
                                        &agent,
                                        task_id,
                                        expected_rev,
                                        capture_safe_jpeg_bytes(
                                            &cfg,
                                            &agent,
                                            allow_privacy_once.load(Ordering::Acquire),
                                            task_id,
                                        ),
                                    )
                                    .await
                                    {
                                        Some(Ok(j)) => Some(j),
                                        Some(Err(SafeCaptureError::PrivacyBlacklist(m))) => {
                                            if let Some(rt) = agent.set_planner_wait(task_id, None) {
                                                broadcast_runtime_state_ext(&app, &rt);
                                            }
                                            if !tool_results.is_empty() {
                                                let _ = session.deliver_tool_outputs_only(std::mem::take(&mut tool_results)).await;
                                            }
                                            flush_unanswered_outputs!();
                                            trigger_privacy_pause!(m);
                                            continue;
                                        }
                                        Some(Err(SafeCaptureError::PrivacyShield | SafeCaptureError::Inactive))
                                        | None => {
                                            if let Some(rt) = agent.set_planner_wait(task_id, None) {
                                                broadcast_runtime_state_ext(&app, &rt);
                                            }
                                            if !tool_results.is_empty() {
                                                let _ = session.deliver_tool_outputs_only(std::mem::take(&mut tool_results)).await;
                                            }
                                            awaiting_model = false;
                                            continue;
                                        }
                                        Some(Err(SafeCaptureError::Failed(_))) => None,
                                    },
                                };

                                // Final privacy check before constructing PlannerContext (protects foreground_title)
                                if let Err(pe) = check_privacy_gate(&cfg, &agent, allow_privacy_once.load(Ordering::Acquire), task_id) {
                                    if let Some(rt) = agent.set_planner_wait(task_id, None) {
                                        broadcast_runtime_state_ext(&app, &rt);
                                    }
                                    if !tool_results.is_empty() {
                                        let _ = session.deliver_tool_outputs_only(std::mem::take(&mut tool_results)).await;
                                    }
                                    flush_unanswered_outputs!();
                                    if let SafeCaptureError::PrivacyBlacklist(m) = pe {
                                        trigger_privacy_pause!(m);
                                    } else {
                                        awaiting_model = false;
                                    }
                                    continue;
                                }

                                let rescue_mem_res = load_and_recall_tier2(
                                    &goal,
                                    &session_bypassed_ids,
                                    PlannerRecallMode::StagnationRescue,
                                );
                                let now_ref = memory::now_ms();
                                for r in rescue_mem_res.surfaced_refs {
                                    candidate_memory_ids.insert(r.memory_id.clone());
                                    memory_usage_map.entry(r.memory_id.clone()).or_insert_with(|| MemoryUsageRecord {
                                        memory_id: r.memory_id,
                                        scope: r.scope,
                                        app_key: r.app_key,
                                        injected_at: now_ref,
                                        matched_steps: Vec::new(),
                                        outcome: "injected".to_string(),
                                    });
                                }
                                let pctx = build_planner_context(
                                    &goal,
                                    &steer_history,
                                    &scratchpad,
                                    &recent_step_summaries,
                                    &format!("停滞自动救场：{stag_reason}"),
                                    rescue_jpg.as_deref().map(|j| BASE64.encode(j)),
                                    rescue_mem_res.prompt_text,
                                );

                                let rescue_res = run_interruptible_future(
                                    &agent,
                                    task_id,
                                    expected_rev,
                                    planner::consult_planner(&cfg, &pctx, Some(&privacy_shield_flag)),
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
                                        let today = record_usage_only!(
                                            "planner",
                                            &cfg.planner_provider,
                                            &cfg.planner_model,
                                            u
                                        );
                                        planner_today_cny_to_check = Some(today);
                                    }
                                    if let Some(advice) = out.data {
                                        let formatted = advice.format_for_controller();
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
                                            "{bypass_note_prefix}【停滞自动破局建议（来自规划模型）】\n{formatted}\n请立即采纳上述策略更换操作路径，切勿重复旧坐标。"
                                        ));
                                    } else {
                                        planner_rescue_note = Some(format!(
                                            "{bypass_note_prefix}【停滞提醒】{stag_reason}。请勿继续重复同一坐标或无效动作，请尝试快捷键、滚动、局部放大或更换入口。"
                                        ));
                                    }
                                } else {
                                    planner_rescue_note = Some(format!(
                                        "{bypass_note_prefix}【停滞提醒】{stag_reason}。请勿继续重复同一坐标或无效动作，请尝试快捷键、滚动、局部放大或更换入口。"
                                    ));
                                }
                            } else {
                                stagnation.reset_counters();
                                planner_rescue_note = Some(format!(
                                    "{bypass_note_prefix}【停滞提醒】{stag_reason}。请勿继续重复同一坐标或无效动作，请尝试快捷键、滚动、局部放大或更换入口。"
                                ));
                            }
                        }

                        // P1-04: check cost budget AFTER Planner calls before starting the next controller turn!
                        if let Some(today_cny) = planner_today_cny_to_check {
                            if let Some(exceed) =
                                budget_guard.check_exceeded(total_cost_cny, today_cny)
                            {
                                if !tool_results.is_empty() {
                                    let _ = session.deliver_tool_outputs_only(std::mem::take(&mut tool_results)).await;
                                }
                                flush_unanswered_outputs!();
                                pause_for_cost_exceed!(exceed, today_cny);
                                continue;
                            }
                        }

                        if !tool_results.is_empty() {
                            flush_unanswered_outputs!();
                            // P0-03: final privacy check before sending post-action frame over the wire
                            match check_privacy_gate(&cfg, &agent, allow_privacy_once.load(Ordering::Acquire), task_id) {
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
                                Ok(()) => {}
                            }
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
                                    Err(SafeCaptureError::Failed(cap_err)) => {
                                        let _ = session.deliver_tool_outputs_only(std::mem::take(&mut tool_results)).await;
                                        awaiting_model = false;
                                        tracing::warn!(task_id = task_id, error = %cap_err, "动作后采屏受阻（疑似系统 UAC / 安全桌面），暂停并提示用户手动确认");
                                        update_subtitle(&app, &cfg, "检测到系统安全弹窗（如 UAC），请手动确认后继续…");
                                        let card_id = uuid::Uuid::new_v4().to_string();
                                        set_active_prompt!(card_id.clone(), PendingInteraction::ManualPause);
                                        let card = UserPromptCard {
                                            id: card_id,
                                            kind: "manual".to_string(),
                                            title: "检测到系统安全弹窗（如 UAC）".to_string(),
                                            detail: format!(
                                                "Windows 在 UAC 管理员提权弹窗或锁屏桌面期间禁止截屏（{cap_err}）。请先手动确认系统弹窗，完成后点击继续执行。"
                                            ),
                                            risk_level: "medium".to_string(),
                                            options: vec![
                                                UserPromptOption { id: "stop".to_string(), label: "停止任务".to_string(), style: "secondary".to_string() },
                                                UserPromptOption { id: "continue".to_string(), label: "已确认，继续执行".to_string(), style: "primary".to_string() },
                                            ],
                                        };
                                        let rt = agent
                                            .pause_with_prompt(task_id, "manual", card)
                                            .unwrap_or_else(|| agent.pause_manual(task_id, "检测到系统安全弹窗（如 UAC），请手动确认后继续"));
                                        show_pill_ext(&app, false);
                                        broadcast_runtime_state_ext(&app, &rt);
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
                                    awaiting_model = true;
                                }
                                Err(SafeCaptureError::PrivacyBlacklist(m)) => {
                                    trigger_privacy_pause!(m);
                                }
                                Err(SafeCaptureError::Failed(cap_err)) => {
                                    awaiting_model = false;
                                    tracing::warn!(task_id = task_id, error = %cap_err, "采屏受阻（疑似系统 UAC / 安全桌面），暂停并提示用户手动确认");
                                    update_subtitle(&app, &cfg, "检测到系统安全弹窗（如 UAC），请手动确认后继续…");
                                    let card_id = uuid::Uuid::new_v4().to_string();
                                    set_active_prompt!(card_id.clone(), PendingInteraction::ManualPause);
                                    let card = UserPromptCard {
                                        id: card_id,
                                        kind: "manual".to_string(),
                                        title: "检测到系统安全弹窗（如 UAC）".to_string(),
                                        detail: format!(
                                            "Windows 在 UAC 管理员提权弹窗或锁屏桌面期间禁止截屏（{cap_err}）。请先手动确认系统弹窗，完成后点击继续执行。"
                                        ),
                                        risk_level: "medium".to_string(),
                                        options: vec![
                                            UserPromptOption { id: "stop".to_string(), label: "停止任务".to_string(), style: "secondary".to_string() },
                                            UserPromptOption { id: "continue".to_string(), label: "已确认，继续执行".to_string(), style: "primary".to_string() },
                                        ],
                                    };
                                    let rt = agent
                                        .pause_with_prompt(task_id, "manual", card)
                                        .unwrap_or_else(|| agent.pause_manual(task_id, "检测到系统安全弹窗（如 UAC），请手动确认后继续"));
                                    show_pill_ext(&app, false);
                                    broadcast_runtime_state_ext(&app, &rt);
                                }
                                Err(_) => {
                                    awaiting_model = false;
                                }
                            }
                        } else {
                            awaiting_model = false;
                        }
                    }

                    Ok(Some(SessionEvent::TurnFinished { summary, turn, usage })) => {
                        if let Some(u) = usage {
                            let today_cny = record_usage_only!(&cfg.controller_provider, &cfg.controller_model, u);
                            if active_prompt.is_none() && agent.snapshot().pause_reason.is_none() {
                                if let Some(exceed) = budget_guard.check_exceeded(total_cost_cny, today_cny) {
                                    pause_for_cost_exceed!(exceed, today_cny);
                                    continue;
                                }
                            }
                        }
                        if is_stale_turn(turn, active_turn, agent.current_revision()) {
                            tracing::debug!(
                                task_id = task_id,
                                event_turn = ?turn,
                                active_turn = active_turn.turn_id,
                                "忽略过期或未绑定的 TurnFinished 事件"
                            );
                            continue;
                        }
                        total_model_turns += 1;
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
                                set_active_prompt!(card_id.clone(), PendingInteraction::ManualPause);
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
                        external_failure_cause = ExternalFailureCause::ModelError;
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
    if let Some(gen) = my_overlay_gen {
        hide_overlay_if_gen_ext(&app, &cfg, gen);
    }

    let total_tokens = total_in_tokens.saturating_add(total_out_tokens);
    let mut involved_apps_vec: Vec<String> = involved_apps_set.into_iter().collect();
    involved_apps_vec.sort();
    let memory_usage_vec: Vec<MemoryUsageRecord> = memory_usage_map.into_values().collect();
    // P0-01: merge runner local flag with THIS task's dedicated immutable `task_privacy_latch`
    // (unaffected even if a newer Task B has already started during session.close()!)
    if privacy_touched || task_privacy_latch.load(Ordering::Acquire) {
        privacy_touched = true;
        trace.mark_privacy_touched();
    }
    trace.set_memory_context(involved_apps_vec.clone(), memory_usage_vec.clone());
    trace.finalize(final_outcome, total_tokens, total_cost_cny);
    tracing::info!(
        task_id = task_id,
        final_outcome = final_outcome,
        steps = step_num,
        turns = total_model_turns,
        tokens = total_tokens,
        cost_cny = total_cost_cny,
        privacy_touched = privacy_touched,
        "任务结束"
    );

    // M4.4: Deterministic attribution & health update (never penalizes on external failures)
    let task_succeeded = final_outcome == "completed";
    let any_demoted = memory::health::apply_attributed_outcomes(
        &adopted_memory_ids,
        &session_bypassed_ids,
        task_succeeded,
        external_failure_cause,
    )
    .unwrap_or(false);

    // M4.5 + P1-06: smooth_adopted_repeat ONLY holds when verified app experience/workflow was adopted
    // (NEVER triggered by an unrelated global preference!)
    let smooth_adopted_repeat = task_succeeded
        && verified_app_memory_adopted
        && steer_count == 0
        && stagnation_events == 0
        && session_bypassed_ids.is_empty()
        && !has_explicit_memory_intent;

    let mut dirty_signals = Vec::new();
    if steer_count > 0 {
        dirty_signals.push("steer".to_string());
    }
    if stagnation_events > 0 {
        dirty_signals.push("stagnation".to_string());
    }
    if !session_bypassed_ids.is_empty() {
        dirty_signals.push("bypass".to_string());
    }
    if task_succeeded && step_num >= 3 && !smooth_adopted_repeat {
        dirty_signals.push("explore".to_string());
    }
    if any_demoted {
        dirty_signals.push("demoted".to_string());
    }
    let learning_eligible = !privacy_touched;
    // P1-01: only attach trace_slug to dirty_apps when trace recording is enabled on disk,
    // so non-persisted runs never plant phantom trace IDs that block dirty-app cleanup.
    let persisted_trace_id = if cfg.trace_recording_enabled {
        task_slug.as_str()
    } else {
        ""
    };
    memory::record_task_end_and_dirty_signals(
        persisted_trace_id,
        &involved_apps_vec,
        &dirty_signals,
        any_demoted || !session_bypassed_ids.is_empty(),
        learning_eligible,
    );

    // M4.3 + P1-07: Non-blocking Track-A immediate Learner (0 LLM calls on smooth routine repeat;
    // allow-listed in-memory LearningTrace never writes raw traces when trace_recording_enabled == false).
    let bypass_succeeded = task_succeeded && !session_bypassed_ids.is_empty();
    let daily_budget_exceeded =
        cfg.max_daily_cost_cny > 0.0 && latest_today_cost_cny >= cfg.max_daily_cost_cny;
    if should_run_immediate_learner(
        cfg.auto_learning,
        cfg.planner_enabled,
        learning_eligible,
        privacy_touched,
        has_explicit_memory_intent,
        smooth_adopted_repeat,
        steer_count,
        step_num,
        stagnation_events,
        bypass_succeeded,
        !session_bypassed_ids.is_empty(),
        final_outcome,
        daily_budget_exceeded,
    ) {
        let learning_trace = LearningTrace {
            task_id: task_slug,
            finished_at: memory::now_ms(),
            sanitized_goal: sanitize_free_text(&goal, 160),
            involved_apps: involved_apps_vec,
            sanitized_steers,
            actions: sanitized_steps,
            memory_usage: memory_usage_vec,
            stagnation_events,
            session_bypassed_ids: session_bypassed_ids.into_iter().collect(),
            bypass_succeeded,
            final_outcome: final_outcome.to_string(),
            sanitized_summary: sanitize_free_text(&final_summary_text, 160),
        };
        spawn_post_task_learner(
            app.clone(),
            task_id,
            cfg.clone(),
            learning_trace,
            has_explicit_memory_intent,
        );
    }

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

/// Checks whether a server turn event is unbound (`None` / `{0,0}`) or belongs to a superseded Revision or Turn ID (P0-01, P0-04).
fn is_stale_turn(
    event_turn: Option<TurnContext>,
    active_turn: TurnContext,
    current_revision: u64,
) -> bool {
    let Some(t) = event_turn else {
        return true;
    };
    if t.revision == 0 || t.turn_id == 0 {
        return true;
    }
    t.revision != current_revision || t.turn_id != active_turn.turn_id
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

fn load_and_recall_tier1(
    goal: &str,
    bypassed_ids: &HashSet<String>,
) -> memory::recall::RecalledMemoryBundle {
    let books = memory::load_playbooks().unwrap_or_default();
    let wfs = memory::load_workflows().unwrap_or_default();
    let prefs = memory::load_preferences().unwrap_or_default();
    let fg = uia::foreground_context();
    let fg_exe = fg.as_ref().map(|f| f.exe_name.as_str()).unwrap_or("");
    let fg_title = fg.as_ref().map(|f| f.title.as_str()).unwrap_or("");
    recall_for_controller(
        &books,
        &wfs,
        &prefs,
        goal,
        fg_exe,
        fg_title,
        bypassed_ids,
        memory::now_ms(),
    )
}

fn load_and_recall_tier2(
    goal: &str,
    bypassed_ids: &HashSet<String>,
    mode: PlannerRecallMode,
) -> PlannerRecallResult {
    let books = memory::load_playbooks().unwrap_or_default();
    let wfs = memory::load_workflows().unwrap_or_default();
    let prefs = memory::load_preferences().unwrap_or_default();
    let fg = uia::foreground_context();
    let fg_exe = fg.as_ref().map(|f| f.exe_name.as_str()).unwrap_or("");
    let fg_title = fg.as_ref().map(|f| f.title.as_str()).unwrap_or("");
    recall_for_planner(
        &books,
        &wfs,
        &prefs,
        goal,
        fg_exe,
        fg_title,
        bypassed_ids,
        mode,
        memory::now_ms(),
    )
}

fn build_planner_context(
    goal: &str,
    steer_history: &str,
    scratchpad: &str,
    recent_steps: &[String],
    question_or_reason: &str,
    screenshot_jpeg_b64: Option<String>,
    memory_context: String,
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
        memory_context,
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
        subtitle_position: cfg.subtitle_position.clone(),
        opacity: cfg.overlay_opacity,
    };
    show_overlay_ext(app, cfg, &directive).ok().map(|(_, gen)| gen)
}

/// Runs an async future while checking `agent` BEFORE first poll and every 80ms so stop,
/// human takeover, or steering aborts immediately (< 100ms) without even starting an expired HTTP request (P1-06).
async fn run_interruptible_future<F, T>(
    agent: &Arc<AgentController>,
    task_id: u64,
    expected_rev: u64,
    fut: F,
) -> Option<T>
where
    F: Future<Output = T>,
{
    if !agent.is_active_task(task_id) || agent.current_revision() != expected_rev {
        return None;
    }
    tokio::pin!(fut);
    let mut ticker = tokio::time::interval(Duration::from_millis(80));
    ticker.tick().await; // consume immediate zero-delay tick
    loop {
        tokio::select! {
            _ = ticker.tick() => {
                if !agent.is_active_task(task_id) || agent.current_revision() != expected_rev {
                    return None;
                }
            }
            res = &mut fut => return Some(res),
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
    bypassed_ids: &HashSet<String>,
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

    // P0-03: check pause / privacy state BEFORE opening the new connection
    let snap = agent.snapshot();
    if !snap.active || snap.task_id != Some(task_id) || snap.privacy_shield || snap.pause_reason.is_some() {
        return Err(RebuildError::PrivacyShieldOrPaused);
    }

    let recalled = load_and_recall_tier1(goal, bypassed_ids);
    let model_identity_block = format_runtime_model_identity(cfg);
    let fresh_prompt = build_controller_system_prompt_full(
        goal,
        progress_notes,
        &recalled.prompt_block,
        &model_identity_block,
    );
    let new_conn = open_controller_session(cfg, fresh_prompt, Some(agent.privacy_shield_flag()))
        .await
        .map_err(RebuildError::Fatal)?;
    let session = new_conn.session;
    session.bind_privacy_shield_flag(agent.privacy_shield_flag());
    let events_rx = new_conn.events;

    // P0-03: RE-CHECK task, revision, pause, and privacy AFTER the multi-second WS handshake
    // before capturing or transmitting ANY pixels on the new connection!
    let snap_after = agent.snapshot();
    if !snap_after.active
        || snap_after.task_id != Some(task_id)
        || snap_after.privacy_shield
        || snap_after.pause_reason.is_some()
        || agent.current_revision() != turn.revision
    {
        let _ = session.close().await;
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
            let _ = session.close().await;
            return Err(RebuildError::PrivacyBlacklist(m));
        }
        Err(SafeCaptureError::PrivacyShield | SafeCaptureError::Inactive) => {
            let _ = session.close().await;
            return Err(RebuildError::PrivacyShieldOrPaused);
        }
        Err(SafeCaptureError::Failed(e)) => {
            let _ = session.close().await;
            return Err(RebuildError::Fatal(format!("重连后采屏失败: {e}")));
        }
    };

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
        detail: "当前网络/模型服务连续无响应。可点「重试继续」重新连接，或直接输入新指令纠偏。".to_string(),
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
        subtitle_position: cfg.subtitle_position.clone(),
        opacity: cfg.overlay_opacity,
    };
    let _ = app.emit_to("overlay", "overlay-directive", &directive);
    let _ = app.emit_to("pill", "overlay-directive", &directive);
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::platform::privilege::{ForegroundWindowInfo, WindowRect};

    #[test]
    fn stale_turn_fence_rejects_none_zero_and_mismatched_turns() {
        let active = TurnContext {
            revision: 12,
            turn_id: 4,
        };
        // Exact match -> allowed
        assert!(!is_stale_turn(Some(active), active, 12));
        // P0-04: unbound None or {0,0} MUST be rejected!
        assert!(is_stale_turn(None, active, 12));
        assert!(is_stale_turn(Some(TurnContext::default()), active, 12));
        // Old revision arriving after steer -> REJECTED (P0-01)
        assert!(is_stale_turn(
            Some(TurnContext {
                revision: 10,
                turn_id: 3
            }),
            active,
            12
        ));
        // Same revision but older turn_id -> REJECTED
        assert!(is_stale_turn(
            Some(TurnContext {
                revision: 12,
                turn_id: 3
            }),
            active,
            12
        ));
        // Revision bumped since turn started -> REJECTED
        assert!(is_stale_turn(Some(active), active, 13));
    }

    #[test]
    fn high_risk_target_verification_blocks_switched_window_or_changed_button() {
        let hr = PendingHighRisk {
            call_id: "c1".to_string(),
            action: Action::Click {
                x: 500.0,
                y: 500.0,
                button: "left".to_string(),
                clicks: 1,
            },
            reason: "点击支付".to_string(),
            hit: HighRiskHit {
                category: crate::agent::guard::HighRiskCategory::Payment,
                title: "支付确认".to_string(),
                detail: "test".to_string(),
                target_label: "支付".to_string(),
            },
            paused_at: Instant::now(),
            paused_revision: 5,
            paused_interruption_seq: 2,
            paused_external_input_epoch: 0,
            target_hwnd: Some(1001),
            target_exe: "chrome.exe".to_string(),
            target_title: "收银台".to_string(),
            target_uia: Some(ElementInfo {
                name: "提交订单".to_string(),
                automation_id: "pay-btn".to_string(),
                control_type_name: "Button".to_string(),
            }),
            model_note: String::new(),
        };

        let same_win = ForegroundWindowInfo {
            hwnd: 1001,
            pid: 1,
            title: "收银台".to_string(),
            exe_name: "chrome.exe".to_string(),
            rect: WindowRect { x: 0, y: 0, width: 1000, height: 800 },
            is_elevated: false,
        };
        let other_win = ForegroundWindowInfo {
            hwnd: 2002,
            pid: 2,
            title: "微信".to_string(),
            exe_name: "WeChat.exe".to_string(),
            rect: WindowRect { x: 0, y: 0, width: 1000, height: 800 },
            is_elevated: false,
        };
        let same_btn = ElementInfo {
            name: "提交订单".to_string(),
            automation_id: "pay-btn".to_string(),
            control_type_name: "Button".to_string(),
        };
        let diff_btn = ElementInfo {
            name: "删除全部".to_string(),
            automation_id: "del-btn".to_string(),
            control_type_name: "Button".to_string(),
        };

        // Matching window + matching UIA button -> allowed
        assert!(high_risk_target_still_matches(&hr, Some(&same_win), Some(&same_btn)));
        // Same window, changed title (e.g. switched browser tab / chat contact) -> BLOCKED (P0-01)
        let mut diff_tab = same_win.clone();
        diff_tab.title = "另一标签页".to_string();
        assert!(!high_risk_target_still_matches(&hr, Some(&diff_tab), Some(&same_btn)));
        // P0-01: user switched to Window B during confirmation -> BLOCKED!
        assert!(!high_risk_target_still_matches(&hr, Some(&other_win), Some(&same_btn)));
        // Same window, different element under coordinates (e.g. switched tab/scrolled) -> BLOCKED!
        assert!(!high_risk_target_still_matches(&hr, Some(&same_win), Some(&diff_btn)));
        assert!(!high_risk_target_still_matches(&hr, Some(&same_win), None));
    }

    #[test]
    fn settle_replaced_prompt_never_drops_superseded_call_id() {
        let mut unanswered = Vec::new();
        let replaced = Some(ActivePrompt {
            id: "p1".to_string(),
            kind: PendingInteraction::AskUser {
                call_id: "call_ask_1".to_string(),
            },
        });
        settle_replaced_prompt(replaced, &mut unanswered);
        assert_eq!(unanswered, vec!["call_ask_1".to_string()]);
    }

    #[test]
    fn pure_answer_color_command_matches_only_safe_color_changes() {
        assert_eq!(
            parse_pure_answer_color_command("把字体改成白色", true).map(|(h, _)| h),
            Some("#ffffff".to_string())
        );
        assert_eq!(
            parse_pure_answer_color_command("换成蓝色字体", true).map(|(h, _)| h),
            Some("#2563eb".to_string())
        );
        assert_eq!(
            parse_pure_answer_color_command("回答框字体改回默认", false).map(|(h, _)| h),
            Some("#0f172a".to_string())
        );
        assert_eq!(
            parse_pure_answer_color_command("把字色改成 #10B981", true).map(|(h, _)| h),
            Some("#10b981".to_string())
        );
        assert_eq!(
            parse_pure_answer_color_command("把字改成红色", true).map(|(h, _)| h),
            Some("#dc2626".to_string())
        );
        assert_eq!(
            parse_pure_answer_color_command("修改回答字体的颜色为绿色", false).map(|(h, _)| h),
            Some("#16a34a".to_string())
        );
        // Outer boundary quote/bracket typo tolerance (without relaxing inner grammar!)
        assert_eq!(
            parse_pure_answer_color_command("「把字色改成 #10B981", true).map(|(h, _)| h),
            Some("#10b981".to_string())
        );
        assert_eq!(
            parse_pure_answer_color_command("「把字色改成 #10B981」", true).map(|(h, _)| h),
            Some("#10b981".to_string())
        );
        assert_eq!(
            parse_pure_answer_color_command("“把字体改成白色”", true).map(|(h, _)| h),
            Some("#ffffff".to_string())
        );
        assert_eq!(
            parse_pure_answer_color_command("把字体改成蓝色。", true).map(|(h, _)| h),
            Some("#2563eb".to_string())
        );
        // Guard against false "color changed" summary when engineering did not apply font_color
        assert!(guard_unapplied_font_color_summary(
            "completed",
            "把回答框字色弄成薄荷绿",
            "已把回答框字体改成绿色",
            false,
            Some("#10b981"),
            true,
        )
        .contains("未能确认改色指令"));
        assert_eq!(
            guard_unapplied_font_color_summary(
                "completed",
                "把字体改成绿色",
                "已改为绿色",
                true,
                Some("#10b981"),
                true,
            ),
            "已改为绿色"
        );
        assert_eq!(
            guard_unapplied_font_color_summary("completed", "随便问问", "回答内容", false, None, true),
            "回答内容"
        );
        // When card is closed, generic "把字体改成白色" must NOT fire (could be Word/PPT!)
        assert!(parse_pure_answer_color_command("把字体改成白色", false).is_none());

        // P1-04 / P1-A: real desktop formatting / selection / positional / compound actions MUST NOT hit fast-path
        assert!(parse_pure_answer_color_command("把第一行字体改成红色", true).is_none());
        assert!(parse_pure_answer_color_command("把第二页字体改成蓝色", true).is_none());
        assert!(parse_pure_answer_color_command("把当前字体改成绿色", true).is_none());
        assert!(parse_pure_answer_color_command("把字体改成红色再加粗", true).is_none());
        assert!(parse_pure_answer_color_command("把选中的文字改成红色", true).is_none());
        assert!(parse_pure_answer_color_command("把这一段字体改成蓝色", true).is_none());
        assert!(parse_pure_answer_color_command("把幻灯片文字设为白色", true).is_none());
        assert!(parse_pure_answer_color_command("把 WPS 里的字体改成绿色", true).is_none());
        assert!(parse_pure_answer_color_command("用红色字体解释一下这个报错是什么", true).is_none());
        assert!(parse_pure_answer_color_command("在 Word 里把标题字体改成蓝色", true).is_none());
        assert!(parse_pure_answer_color_command("打开计算器算 128 乘以 36", true).is_none());
    }

    #[test]
    fn finish_policy_never_bypasses_verifier_for_multistep_or_rejected_tasks() {
        // P0-01 case 1: multi-step task with keep_content=true MUST NOT skip verification or open card
        let p_multi = classify_finish_policy(
            "completed",
            3,
            0,
            false,
            Some("card"),
            None,
            true,
            "打开记事本写一段介绍",
            true,
        );
        assert!(!p_multi.skip_verify);
        assert!(!p_multi.open_answer_card);

        // P0-01 case 2: after 2 verification rejects, display_mode="card" / keep_content=true MUST NOT bypass human confirmation
        let p_rejected = classify_finish_policy(
            "completed",
            0,
            2,
            false,
            Some("card"),
            None,
            true,
            "解释这个报错是什么意思？",
            false,
        );
        assert!(!p_rejected.skip_verify);
        assert!(!p_rejected.open_answer_card);

        // P0-B + P1-02 cases: zero-step desktop action / chained-action commands MUST NOT skip Verifier
        for action_goal in [
            "打开记事本并保存文件",
            "帮我打开计算器好吗？",
            "帮我看一下并关闭这个报错窗口",
            "打开浏览器搜索什么是 Rust",
            "把这段文字翻译后保存到记事本",
            "帮我看看并勾选这个选项",
            "帮我看看并清空回收站",
            "帮我看看并卸载这个软件",
            "把这段文字翻译后替换原文",
            "帮我启动桌面上的游戏",
            "如果看到弹窗就帮我关闭它",
            "请帮我启动游戏然后回答一下流程是什么",
        ] {
            let p = classify_finish_policy(
                "completed",
                0,
                0,
                false,
                Some("card"),
                None,
                false,
                action_goal,
                false,
            );
            assert!(!p.skip_verify, "goal `{action_goal}` must NOT skip Verifier");
            assert!(!p.open_answer_card, "goal `{action_goal}` must NOT open card");
        }

        // Genuine hypothetical / procedural / explicit-answer questions DO open Answer Card!
        for inquiry_goal in [
            "屏幕上这个报错是什么意思？",
            "如果让你启动游戏，流程是什么",
            "回答一下，如果让你启动一款游戏，流程是什么",
            "使用回答框回答刚刚的问题",
            "如何关闭 Windows 自动更新？",
            "启动游戏一般是什么步骤？",
        ] {
            let p = classify_finish_policy(
                "completed",
                0,
                0,
                false,
                Some("card"),
                None,
                false,
                inquiry_goal,
                false,
            );
            assert!(p.open_answer_card, "goal `{inquiry_goal}` should open Answer Card");
            assert!(p.skip_verify, "goal `{inquiry_goal}` should skip desktop-diff Verifier");
        }

        // P0-B case: initial inquiry steered mid-flight into another command MUST NOT keep Verifier exemption
        let p_steered = classify_finish_policy(
            "completed",
            0,
            0,
            true,
            Some("card"),
            None,
            false,
            "屏幕上这个报错是什么意思？",
            false,
        );
        assert!(!p_steered.skip_verify);
        assert!(!p_steered.open_answer_card);

        // Genuine zero-step inquiry DOES open Answer Card & skip desktop-diff Verifier
        let p_inquiry = classify_finish_policy(
            "completed",
            0,
            0,
            false,
            Some("card"),
            None,
            false,
            "屏幕上这个报错是什么意思？",
            false,
        );
        assert!(p_inquiry.open_answer_card);
        assert!(p_inquiry.skip_verify);
        assert!(!p_inquiry.preserve_existing_content);
    }

    #[test]
    fn fast_color_revision_change_never_leaves_orphan_active_task() {
        // P0-A: if Revision bumps during disk save, settle_fast_color_task MUST still finish
        // the active task so no orphan `active=true` state without a Runner can ever remain!
        let agent = AgentController::new(false, false);
        let mut cfg = AppConfig::default();
        if let Some(p) = cfg.providers.iter_mut().find(|p| p.id == cfg.controller_provider) {
            p.api_key = "sk-test-dummy".to_string();
        }
        let (rt_start, is_new) = agent
            .submit_or_steer("把字体改成白色".to_string(), &cfg)
            .unwrap();
        assert!(is_new);
        let tid = rt_start.task_id.unwrap();
        let start_rev = rt_start.revision;

        // Simulate mid-save typing pause / takeover bumping Revision
        let _ = agent.bump_revision_on_typing(tid, true);
        assert_ne!(agent.current_revision(), start_rev);
        assert!(agent.is_active_task(tid));

        let settled = settle_fast_color_task(&agent, tid, start_rev, "已将回答框字体颜色改为白色")
            .expect("must settle active task even after Revision bump");
        assert!(!settled.active);
        assert!(!agent.is_active_task(tid));
    }

    #[test]
    fn fast_color_command_drain_preserves_steer_across_interrupt_orderings() {
        // P1-01: `Interrupt -> Steer` MUST preserve Steer (never break early on Interrupt)
        let (tx1, mut rx1) = mpsc::unbounded_channel();
        tx1.send(RunnerCommand::Interrupt).unwrap();
        tx1.send(RunnerCommand::Steer("打开计算器".to_string())).unwrap();
        assert_eq!(
            drain_fast_color_commands(&mut rx1),
            FastColorCmdDecision::Steered("打开计算器".to_string())
        );

        // `Steer -> Interrupt` MUST also preserve Steer
        let (tx2, mut rx2) = mpsc::unbounded_channel();
        tx2.send(RunnerCommand::Steer("换成蓝色字体".to_string())).unwrap();
        tx2.send(RunnerCommand::Interrupt).unwrap();
        assert_eq!(
            drain_fast_color_commands(&mut rx2),
            FastColorCmdDecision::Steered("换成蓝色字体".to_string())
        );

        // Unrecoverable `Stop` always wins over Steer / Interrupt
        let (tx3, mut rx3) = mpsc::unbounded_channel();
        tx3.send(RunnerCommand::Steer("打开记事本".to_string())).unwrap();
        tx3.send(RunnerCommand::Stop).unwrap();
        assert_eq!(drain_fast_color_commands(&mut rx3), FastColorCmdDecision::Stopped);
    }

    #[test]
    fn fast_color_interrupted_atomic_settle_rescues_late_steer() {
        // P1-01: directly exercises the production `try_settle_fast_color_atomic` used by
        // `FastColorCmdDecision::Interrupted`: if a Steer arrives after initial Interrupt drain
        // and before acquiring `active_runner_tx`, it MUST be rescued instead of dropped!
        let agent = AgentController::new(false, false);
        let mut cfg = AppConfig::default();
        if let Some(p) = cfg
            .providers
            .iter_mut()
            .find(|p| p.id == cfg.controller_provider)
        {
            p.api_key = "sk-test-dummy".to_string();
        }
        let (rt, _) = agent
            .submit_or_steer("把字体改成白色".to_string(), &cfg)
            .unwrap();
        let tid = rt.task_id.unwrap();
        let (tx, mut rx) = mpsc::unbounded_channel();
        let slot = Mutex::new(Some((tid, tx.clone())));

        // 1. Initial drain sees only Interrupt -> enters Interrupted exit branch
        tx.send(RunnerCommand::Interrupt).unwrap();
        assert_eq!(
            drain_fast_color_commands(&mut rx),
            FastColorCmdDecision::Interrupted
        );

        // 2. Before Runner acquires `active_runner_tx`, submit thread sends Steer!
        tx.send(RunnerCommand::Steer("打开计算器".to_string())).unwrap();

        // 3. Interrupted branch's `try_settle_fast_color_atomic(..., allow_steer_rescue=true)`
        // MUST rescue the Steer and keep the task & runner slot alive!
        match try_settle_fast_color_atomic(
            &agent,
            &slot,
            &mut rx,
            tid,
            None,
            "已取消字体颜色修改",
            true,
        ) {
            FastColorExit::ContinueSteer(text) => assert_eq!(text, "打开计算器"),
            FastColorExit::Settled(_) => panic!("late Steer arrived before lock must be rescued"),
        }
        assert!(agent.is_active_task(tid));
        assert!(slot.lock().unwrap().is_some());

        // 4. When no Steer is queued, Interrupted settles task & clears slot atomically!
        match try_settle_fast_color_atomic(
            &agent,
            &slot,
            &mut rx,
            tid,
            None,
            "已取消字体颜色修改",
            true,
        ) {
            FastColorExit::Settled(Some(final_rt)) => assert!(!final_rt.active),
            other => panic!("expected atomic settlement when queue empty, got {other:?}"),
        }
        assert!(!agent.is_active_task(tid));
        assert!(slot.lock().unwrap().is_none());
    }

    #[test]
    fn only_uipi_blocked_interaction_authorizes_restart_admin_choice() {
        // P1-01: model-supplied AskUser option named "restart_admin" must NEVER trigger admin restart
        let ask = PendingInteraction::AskUser {
            call_id: "call_1".to_string(),
        };
        assert!(!is_authorized_admin_restart_choice(&ask, "restart_admin"));
        assert!(!is_authorized_admin_restart_choice(
            &PendingInteraction::ManualPause,
            "restart_admin"
        ));
        assert!(is_authorized_admin_restart_choice(
            &PendingInteraction::UipiBlocked,
            "restart_admin"
        ));
        assert!(!is_authorized_admin_restart_choice(
            &PendingInteraction::UipiBlocked,
            "continue"
        ));
    }

    #[test]
    fn inquiry_and_memory_query_classifiers_distinguish_questions_from_actions() {
        assert!(looks_like_inquiry_goal("这个报错是什么意思？"));
        assert!(looks_like_inquiry_goal("帮我解释一下屏幕上的这段代码"));
        assert!(!looks_like_inquiry_goal("打开计算器算 128 乘以 36"));

        assert!(is_nl_memory_query("你记得我平时用什么浏览器吗？"));
        assert!(is_nl_memory_query("我有哪些偏好"));
        assert!(!is_nl_memory_query("记住，以后默认使用 Chrome"));
        assert!(!is_nl_memory_query("忘掉我之前说的默认保存位置"));
    }

    #[test]
    fn guard_unapplied_font_color_preserves_blocked_and_unverified_feedback() {
        // R08-1: status == "blocked" MUST preserve login/handoff prompt verbatim
        let blocked = guard_unapplied_font_color_summary(
            "blocked",
            "帮我登录公司邮箱",
            "需要你亲自输入账号密码完成登录",
            false,
            Some("#ffffff"),
            true,
        );
        assert_eq!(blocked, "需要你亲自输入账号密码完成登录");

        // R08-2: desktop formatting task (like Word font color) + unverified warning MUST keep
        // BOTH original summary AND unverified warning (never overwritten by Answer Card guidance!)
        let word_task = guard_unapplied_font_color_summary(
            "completed",
            "把 Word 第一段字体改成绿色",
            "已将第一段字体修改为绿色",
            false,
            Some("#10b981"),
            false,
        );
        assert!(word_task.contains("已将第一段字体修改为绿色"));
        assert!(word_task.contains("复核服务暂不可用"));
        assert!(word_task.contains("未应用附加字体颜色变更"));
        assert!(!word_task.contains("未能确认改色指令"));

        // R08-3: explicit Answer-Card unparsed recolor attempt replaces false "已改色" with honest
        // guidance AND STILL preserves unverified warning when verified == false!
        let unparsed_recolor = guard_unapplied_font_color_summary(
            "completed",
            "把那个回答框的字色弄绿一点",
            "已把回答框字体改成绿色",
            false,
            Some("#10b981"),
            false,
        );
        assert!(unparsed_recolor.contains("未能确认改色指令"));
        assert!(unparsed_recolor.contains("复核服务暂不可用"));
        assert!(!unparsed_recolor.contains("已把回答框字体改成绿色"));

        // R08-4: when color WAS actually applied, base summary stays untouched
        let applied = guard_unapplied_font_color_summary(
            "completed",
            "把字体改成白色",
            "已将回答框字体改成白色",
            true,
            Some("#ffffff"),
            true,
        );
        assert_eq!(applied, "已将回答框字体改成白色");
    }
}
