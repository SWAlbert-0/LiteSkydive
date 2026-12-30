use chrono::Local;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tauri::{AppHandle, Emitter, Manager};

use crate::agent::AgentController;
use crate::app::AppState;
use crate::config::AppConfig;
use crate::memory::learner::{commit_patch_in, CommitOptions, MemoryPatchProposal};
use crate::memory::learning_trace::{load_sanitized_trace_from_dir, sanitize_free_text};
use crate::memory::{
    io_lock, load_memory_state_in, load_playbooks_in, load_preferences_in, load_workflows_in,
    now_ms, save_memory_state_in, DirtyAppMarker, ExperienceSource, MemoryState,
};
use crate::model::planner;
use crate::storage;
use crate::telemetry;

/// Idle & scheduling defaults from DESIGN.md §6.4.
pub const DREAM_IDLE_MIN_MS: u64 = 3 * 60 * 1000;
pub const DREAM_POST_TASK_COOLDOWN_MS: i64 = 2 * 60 * 1000;
pub const DREAM_POLL_INTERVAL_SECS: u64 = 300;
pub const DREAM_MAX_DAILY_RUNS: u32 = 2;
pub const DREAM_MIN_DIVERSE_TRACES: usize = 3;
const DREAM_MANUAL_TIMEOUT_SECS: u64 = 45;
const DREAM_AUTO_TIMEOUT_SECS: u64 = 35;
const DREAM_MAX_TOKENS: u32 = 2048;
const DREAM_MAX_TRACES_IN_PROMPT: usize = 4;
const DREAM_MAX_STEPS_PER_TRACE: usize = 12;
const DREAM_TRACES_CHAR_BUDGET: usize = 6000;

/// Single-flight atomic guard preventing manual "整理记忆" and background Dreaming from
/// overlapping and colliding on `memory_revision`.
static DREAM_IN_FLIGHT: AtomicBool = AtomicBool::new(false);

/// Monotonic sequence counter for manual organize status events so a remounted Settings tab
/// can sync both in-flight progress AND a missed terminal failure result without re-showing
/// already-dismissed banners (P2-02).
static ORGANIZE_EVENT_SEQ: AtomicU64 = AtomicU64::new(0);

/// Live or last-terminal snapshot for manual organize (P2-02).
static CURRENT_ORGANIZE_PROGRESS: Mutex<Option<OrganizeProgressEvent>> = Mutex::new(None);

pub fn current_organize_progress() -> Option<OrganizeProgressEvent> {
    CURRENT_ORGANIZE_PROGRESS.lock().unwrap().clone()
}

struct DreamInFlightGuard {
    manual_app: Option<AppHandle>,
    terminal_emitted: bool,
}

impl DreamInFlightGuard {
    fn try_acquire(manual_app: Option<AppHandle>) -> Option<Self> {
        DREAM_IN_FLIGHT
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .ok()
            .map(|_| Self {
                manual_app,
                terminal_emitted: false,
            })
    }

    fn finish_manual(&mut self, ok: bool, message: &str) {
        if let Some(ref app) = self.manual_app {
            self.terminal_emitted = true;
            let seq = ORGANIZE_EVENT_SEQ.fetch_add(1, Ordering::AcqRel) + 1;
            let ev = OrganizeProgressEvent {
                seq,
                stage: "done".to_string(),
                message: message.to_string(),
                ok: Some(ok),
            };
            *CURRENT_ORGANIZE_PROGRESS.lock().unwrap() = Some(ev.clone());
            let _ = app.emit("memory-organize-progress", ev);
        }
    }
}

impl Drop for DreamInFlightGuard {
    fn drop(&mut self) {
        if !self.terminal_emitted {
            if let Some(ref app) = self.manual_app {
                let seq = ORGANIZE_EVENT_SEQ.fetch_add(1, Ordering::AcqRel) + 1;
                let ev = OrganizeProgressEvent {
                    seq,
                    stage: "done".to_string(),
                    message: "记忆整理未能完成，已有记忆已保留，请重试".to_string(),
                    ok: Some(false),
                };
                *CURRENT_ORGANIZE_PROGRESS.lock().unwrap() = Some(ev.clone());
                let _ = app.emit("memory-organize-progress", ev);
            }
        }
        DREAM_IN_FLIGHT.store(false, Ordering::Release);
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct OrganizeProgressEvent {
    pub seq: u64,
    pub stage: String,
    pub message: String,
    #[serde(default)]
    pub ok: Option<bool>,
}

fn emit_organize_progress(
    app: &AppHandle,
    is_manual: bool,
    stage: &str,
    message: impl Into<String>,
) {
    if is_manual {
        let seq = ORGANIZE_EVENT_SEQ.fetch_add(1, Ordering::AcqRel) + 1;
        let ev = OrganizeProgressEvent {
            seq,
            stage: stage.to_string(),
            message: message.into(),
            ok: None,
        };
        *CURRENT_ORGANIZE_PROGRESS.lock().unwrap() = Some(ev.clone());
        let _ = app.emit("memory-organize-progress", ev);
    }
}

/// Availability classification for an unconsumed `trace_id` recorded in `DirtyAppMarker` (P1-01).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PendingTraceAvailability {
    /// Trace exists on disk, is readable, finished, learning-eligible, and not forgotten -> keep dirty.
    Available,
    /// Trace never existed on disk (`NotFound`: recording disabled or pruned by rolling retention),
    /// or its metadata is permanently ineligible / forgotten -> prune from marker WITHOUT fabricating
    /// into `consumed_trace_ids`.
    PermanentlyUnavailable,
    /// Non-`NotFound` IO error (temporary lock / permission / transient FS failure) -> keep dirty.
    TransientIoError,
}

/// Unified forgotten-trace predicate shared by candidate collection AND post-Dreaming
/// availability checks so cross-app traces forgotten on ANY involved app can never stay
/// permanently pending in another app's dirty marker (P1-01).
fn is_trace_forgotten_for_involved_apps(
    st: &MemoryState,
    finished_at: i64,
    app_key: Option<&str>,
    involved_apps: &[String],
) -> bool {
    if st.is_trace_forgotten(None, finished_at) {
        return true;
    }
    if let Some(k) = app_key {
        if st.is_trace_forgotten(Some(k), finished_at) {
            return true;
        }
    }
    involved_apps
        .iter()
        .any(|a| st.is_trace_forgotten(Some(a), finished_at))
}

fn is_safe_trace_id_segment(tid: &str) -> bool {
    !tid.is_empty() && !tid.contains('/') && !tid.contains('\\') && !tid.contains("..")
}

fn inspect_pending_trace_availability(
    traces_dir: &Path,
    st: &MemoryState,
    app_key: &str,
    tid: &str,
) -> PendingTraceAvailability {
    if !is_safe_trace_id_segment(tid) {
        return PendingTraceAvailability::PermanentlyUnavailable;
    }
    let meta_path = traces_dir.join(tid).join("meta.json");
    let raw = match std::fs::read_to_string(&meta_path) {
        Ok(s) => s,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            return PendingTraceAvailability::PermanentlyUnavailable;
        }
        Err(_) => return PendingTraceAvailability::TransientIoError,
    };
    let Ok(meta) = serde_json::from_str::<crate::telemetry::TraceMeta>(&raw) else {
        return PendingTraceAvailability::PermanentlyUnavailable;
    };
    let Some(finished_at) = meta.finished_at else {
        return PendingTraceAvailability::PermanentlyUnavailable;
    };
    if !meta.learning_eligible || meta.privacy_touched || meta.final_status == "running" {
        return PendingTraceAvailability::PermanentlyUnavailable;
    }
    if is_trace_forgotten_for_involved_apps(st, finished_at, Some(app_key), &meta.involved_apps) {
        return PendingTraceAvailability::PermanentlyUnavailable;
    }
    PendingTraceAvailability::Available
}

/// Returns true when any focused dirty app has a pending unconsumed trace currently blocked by
/// a temporary IO error (so automatic Dreaming can defer without burning daily quota or money).
fn focused_apps_have_transient_trace_io_error(
    traces_dir: &Path,
    st: &MemoryState,
    focused_apps: &[String],
) -> bool {
    for app_key in focused_apps {
        if let Some(marker) = st.dirty_apps.get(app_key) {
            for tid in &marker.trace_ids {
                if st.consumed_trace_ids.iter().any(|c| c == tid) {
                    continue;
                }
                if inspect_pending_trace_availability(traces_dir, st, app_key, tid)
                    == PendingTraceAvailability::TransientIoError
                {
                    return true;
                }
            }
        }
    }
    false
}

/// Reconciles a focused `DirtyAppMarker` after a completed Dreaming pass (including `noOp`)
/// (P1-01, P1-02, P2-01):
/// 1. Prunes permanently unavailable trace IDs (never persisted, pruned by retention, privacy/forgotten)
///    from `marker.trace_ids` WITHOUT fabricating them into `st.consumed_trace_ids`.
/// 2. Keeps the dirty marker if:
///    - the app had eligible traces truncated by prompt caps (`unincluded_apps`), OR
///    - newer dirty updates arrived since snapshot (`marker.updated_at > snap_ts`), OR
///    - any remaining unconsumed `trace_id` is still `Available` on disk or hit `TransientIoError`.
/// 3. Otherwise removes the dirty marker so subsequent idle polls don't repeat useless paid Dreaming.
fn reconcile_dirty_app_after_dreaming(
    traces_dir: &Path,
    st: &mut MemoryState,
    app_key: &str,
    snap_ts: i64,
    unincluded_apps: &HashSet<String>,
) {
    let Some(marker_snapshot) = st.dirty_apps.get(app_key).cloned() else {
        return;
    };

    let mut kept_trace_ids = Vec::with_capacity(marker_snapshot.trace_ids.len());
    let mut has_pending_available_or_io_err = false;

    for tid in &marker_snapshot.trace_ids {
        if st.consumed_trace_ids.iter().any(|c| c == tid) {
            kept_trace_ids.push(tid.clone());
            continue;
        }
        match inspect_pending_trace_availability(traces_dir, st, app_key, tid) {
            PendingTraceAvailability::Available | PendingTraceAvailability::TransientIoError => {
                has_pending_available_or_io_err = true;
                kept_trace_ids.push(tid.clone());
            }
            PendingTraceAvailability::PermanentlyUnavailable => {
                // Prune dead trace ID without fabricating it into `consumed_trace_ids`
            }
        }
    }

    let can_clear = !unincluded_apps.contains(&app_key.to_ascii_lowercase())
        && marker_snapshot.updated_at <= snap_ts
        && !has_pending_available_or_io_err;

    if can_clear {
        st.dirty_apps.remove(app_key);
    } else if let Some(m) = st.dirty_apps.get_mut(app_key) {
        m.trace_ids = kept_trace_ids;
    }
}

/// Exact trace evidence set actually included in the Dreaming prompt (P1-02):
/// guarantees `consumed_trace_ids`, `dirty_apps`, and `evidence_ts` stay 100% consistent with
/// what the model actually saw.
#[derive(Debug, Clone)]
struct CompactedDreamEvidence {
    text: String,
    included_trace_ids: Vec<String>,
    oldest_finished_at: i64,
    unincluded_apps: HashSet<String>,
}

/// Compacts sanitized traces for Dreaming so reasoning models (e.g. MiniMax-M4) stay fast
/// and strictly within `DREAM_TRACES_CHAR_BUDGET` (including `\n` separators & single oversized
/// traces), while tracking exact included trace IDs and unincluded apps (P1-02).
fn compact_traces_for_dreaming(
    traces: &[crate::memory::learning_trace::LearningTrace],
) -> CompactedDreamEvidence {
    let mut lines = Vec::new();
    let mut included_trace_ids = Vec::new();
    let mut oldest_finished_at: Option<i64> = None;
    let mut unincluded_apps = HashSet::new();
    let mut total_chars = 0usize;
    let mut budget_reached = false;

    for tr in traces {
        if budget_reached || lines.len() >= DREAM_MAX_TRACES_IN_PROMPT {
            for a in &tr.involved_apps {
                unincluded_apps.insert(a.to_ascii_lowercase());
            }
            continue;
        }

        let mut block = format!(
            "- 任务「{}」 | 状态:{} | 应用:[{}]",
            sanitize_free_text(&tr.sanitized_goal, 80),
            tr.final_outcome,
            tr.involved_apps.join(",")
        );
        if !tr.sanitized_steers.is_empty() {
            let steers: Vec<String> = tr
                .sanitized_steers
                .iter()
                .take(3)
                .map(|s| sanitize_free_text(s, 60))
                .collect();
            block.push_str(&format!(" | 纠偏:[{}]", steers.join(" / ")));
        }
        if !tr.sanitized_summary.trim().is_empty() {
            block.push_str(&format!(
                " | 结论:{}",
                sanitize_free_text(&tr.sanitized_summary, 90)
            ));
        }
        if tr.stagnation_events > 0 || tr.bypass_succeeded {
            block.push_str(&format!(
                " | 停滞:{} 绕开旧经验成功:{}",
                tr.stagnation_events, tr.bypass_succeeded
            ));
        }
        // Keep key steps (failed/stagnated/screen-changed + tail steps), capped at DREAM_MAX_STEPS_PER_TRACE
        let mut picked: Vec<&crate::memory::learning_trace::SanitizedStep> = tr
            .actions
            .iter()
            .filter(|s| s.receipt_code != "ok" || s.screen_changed)
            .take(DREAM_MAX_STEPS_PER_TRACE)
            .collect();
        if picked.is_empty() {
            picked = tr.actions.iter().take(DREAM_MAX_STEPS_PER_TRACE).collect();
        }
        if !picked.is_empty() {
            block.push_str("\n  步骤:");
            for s in picked {
                block.push_str(&format!(
                    " [{}:{}:{}->{}]",
                    s.step,
                    s.app,
                    s.action_summary,
                    s.receipt_code
                ));
            }
        }

        // Cap even an oversized first trace strictly within `DREAM_TRACES_CHAR_BUDGET`
        if lines.is_empty() && block.chars().count() > DREAM_TRACES_CHAR_BUDGET {
            let mut capped: String = block
                .chars()
                .take(DREAM_TRACES_CHAR_BUDGET.saturating_sub(1))
                .collect();
            capped.push('…');
            block = capped;
        }

        let sep_chars = if lines.is_empty() { 0 } else { 1 };
        let blen = block.chars().count();
        if total_chars + sep_chars + blen > DREAM_TRACES_CHAR_BUDGET && !lines.is_empty() {
            budget_reached = true;
            for a in &tr.involved_apps {
                unincluded_apps.insert(a.to_ascii_lowercase());
            }
            continue;
        }

        total_chars += sep_chars + blen;
        lines.push(block);
        included_trace_ids.push(tr.task_id.clone());
        oldest_finished_at = Some(match oldest_finished_at {
            Some(prev) => prev.min(tr.finished_at),
            None => tr.finished_at,
        });
    }

    let text = if lines.is_empty() {
        "（暂无新的未整理任务轨迹）".to_string()
    } else {
        lines.join("\n")
    };

    CompactedDreamEvidence {
        text,
        included_trace_ids,
        oldest_finished_at: oldest_finished_at.unwrap_or(0),
        unincluded_apps,
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct OrganizeResult {
    pub ok: bool,
    pub changes: usize,
    pub message: String,
}

/// Pure testable eligibility check for automatic idle Dreaming (DESIGN.md §6.4).
pub fn select_auto_dream_target(
    auto_learning: bool,
    planner_enabled: bool,
    task_active: bool,
    privacy_shield: bool,
    human_idle_ms: u64,
    now_ts: i64,
    today_cost_cny: f64,
    max_daily_cost_cny: f64,
    st: &MemoryState,
) -> Option<String> {
    if !auto_learning || !planner_enabled || task_active || privacy_shield {
        return None;
    }
    if st.dirty_apps.is_empty() {
        return None;
    }
    if human_idle_ms < DREAM_IDLE_MIN_MS {
        return None;
    }
    if st.last_task_ended_at > 0
        && now_ts.saturating_sub(st.last_task_ended_at) < DREAM_POST_TASK_COOLDOWN_MS
    {
        return None;
    }
    if st.dream_runs_for_today() >= DREAM_MAX_DAILY_RUNS {
        return None;
    }
    if max_daily_cost_cny > 0.0 && today_cost_cny >= max_daily_cost_cny {
        return None;
    }

    // Pick the first dirty app meeting cheap deterministic consolidation value signals
    st.dirty_apps
        .iter()
        .find(|(_, marker)| dirty_marker_worth_dreaming(marker))
        .map(|(app_key, _)| app_key.clone())
}

pub fn dirty_marker_worth_dreaming(marker: &DirtyAppMarker) -> bool {
    // P1-07: require actual conflict/demotion OR diverse trigger signals (not 3 identical smooth runs)
    marker.has_conflict_or_demoted
        || (marker.trace_ids.len() >= DREAM_MIN_DIVERSE_TRACES && marker.distinct_signals.len() >= 2)
        || marker.distinct_signals.len() >= DREAM_MIN_DIVERSE_TRACES
}

/// Spawns the lightweight background Dreaming polling task (every 5 min; 0 CPU / 0 API when no dirty data).
pub fn spawn_dreaming_scheduler(app: AppHandle) {
    tauri::async_runtime::spawn(async move {
        let mut interval = tokio::time::interval(Duration::from_secs(DREAM_POLL_INTERVAL_SECS));
        interval.tick().await; // skip immediate startup tick
        loop {
            interval.tick().await;
            let state = app.state::<AppState>();
            let cfg = state.config.lock().unwrap().clone();
            let rt = state.agent.snapshot();
            let idle_ms = state.hooks.ms_since_last_human_activity();
            let today_cost = telemetry::load_usage_stats().today_cost_cny;
            let Ok(st) = crate::memory::load_memory_state() else {
                continue;
            };

            let target = select_auto_dream_target(
                cfg.auto_learning,
                cfg.planner_enabled,
                rt.active || rt.pending_prompt.is_some(),
                rt.privacy_shield,
                idle_ms,
                now_ms(),
                today_cost,
                cfg.max_daily_cost_cny,
                &st,
            );

            if let Some(app_key) = target {
                tracing::info!(app_key = %app_key, "满足空闲与脏数据条件，启动轻量离线整理（Dreaming）");
                let _ = run_dreaming_pass(&app, &cfg, state.agent.clone(), Some(app_key), false).await;
            }
        }
    });
}

/// Manual "整理记忆" trigger from Settings UI (works even when `auto_learning == false`,
/// still strictly enforces privacy eligibility, `user_locked`, `forget_epoch`, and daily budget).
pub async fn run_manual_organize(app: &AppHandle) -> Result<OrganizeResult, String> {
    let state = app.state::<AppState>();
    let cfg = state.config.lock().unwrap().clone();
    let rt = state.agent.snapshot();
    if rt.active {
        return Ok(OrganizeResult {
            ok: false,
            changes: 0,
            message: "当前有任务正在运行，请待任务结束后再整理记忆".to_string(),
        });
    }
    if rt.privacy_shield {
        return Ok(OrganizeResult {
            ok: false,
            changes: 0,
            message: "隐私遮蔽已开启，无法执行记忆整理".to_string(),
        });
    }
    if !cfg.planner_enabled {
        return Ok(OrganizeResult {
            ok: false,
            changes: 0,
            message: "请先在「模型与接口」中启用规划模型后再整理记忆".to_string(),
        });
    }
    let today_cost = telemetry::load_usage_stats().today_cost_cny;
    if cfg.max_daily_cost_cny > 0.0 && today_cost >= cfg.max_daily_cost_cny {
        return Ok(OrganizeResult {
            ok: false,
            changes: 0,
            message: "今日费用已达上限，已暂停记忆整理".to_string(),
        });
    }

    run_dreaming_pass(app, &cfg, state.agent.clone(), None, true).await
}

async fn run_dreaming_pass(
    app: &AppHandle,
    cfg: &AppConfig,
    agent: Arc<AgentController>,
    target_app: Option<String>,
    is_manual: bool,
) -> Result<OrganizeResult, String> {
    let Some(mut flight_guard) = DreamInFlightGuard::try_acquire(if is_manual {
        Some(app.clone())
    } else {
        None
    }) else {
        return Ok(OrganizeResult {
            ok: false,
            changes: 0,
            message: "已有记忆整理正在进行中，请稍候…".to_string(),
        });
    };

    let res = run_dreaming_pass_inner(app, cfg, agent, target_app, is_manual).await;
    match &res {
        Ok(r) => flight_guard.finish_manual(r.ok, &r.message),
        Err(e) => flight_guard.finish_manual(false, &format!("整理失败：{e}（已有记忆已保留，可重试）")),
    }
    res
}

async fn run_dreaming_pass_inner(
    app: &AppHandle,
    cfg: &AppConfig,
    agent: Arc<AgentController>,
    target_app: Option<String>,
    is_manual: bool,
) -> Result<OrganizeResult, String> {
    let privacy_shield: Arc<AtomicBool> = agent.privacy_shield_flag();
    let gen_before = agent.current_stop_generation();
    let priv_epoch_before = agent.privacy_shield_epoch();
    let dir = storage::data_dir()?;

    emit_organize_progress(
        app,
        is_manual,
        "collecting",
        "正在读取已有记忆与近期脱敏任务轨迹…",
    );

    let (
        snapshot_rev,
        snapshot_forget,
        memory_block,
        eligible_traces,
        focused_apps,
        dirty_ts_snapshot,
    ) = {
        let _g = io_lock().lock().unwrap();
        let mut st = load_memory_state_in(&dir)?;
        let books = load_playbooks_in(&dir)?;
        let wfs = load_workflows_in(&dir)?;
        let prefs = load_preferences_in(&dir)?;

        if books.is_empty() && wfs.is_empty() && prefs.is_empty() {
            return Ok(OrganizeResult {
                ok: true,
                changes: 0,
                message: "当前暂无需要整理的记忆".to_string(),
            });
        }

        let focused: Vec<String> = match target_app {
            Some(ref k) => vec![k.clone()],
            None => {
                let mut keys: Vec<String> = st.dirty_apps.keys().cloned().collect();
                if keys.is_empty() {
                    keys = books.keys().take(4).cloned().collect();
                }
                keys
            }
        };

        let mut dirty_ts = BTreeMap::new();
        for k in &focused {
            if let Some(m) = st.dirty_apps.get(k) {
                dirty_ts.insert(k.clone(), m.updated_at);
            }
        }

        let traces_dir = dir.join("traces");
        let traces = collect_eligible_traces_for_dreaming(&traces_dir, &st, &focused);

        // P1-01: if automatic Dreaming found 0 readable traces ONLY because a pending dirty trace
        // hit a temporary IO error, defer cleanly BEFORE burning daily quota or calling Planner!
        // (Manual organize always remains available for user-triggered cleanup of existing memories.)
        if !is_manual
            && traces.is_empty()
            && focused_apps_have_transient_trace_io_error(&traces_dir, &st, &focused)
        {
            return Ok(OrganizeResult {
                ok: false,
                changes: 0,
                message: "待整理轨迹暂时无法读取，已延后自动整理".to_string(),
            });
        }

        // P1-07: atomically reserve automatic daily Dreaming quota BEFORE making the HTTP call
        // so parse errors / preemption can never loop past `DREAM_MAX_DAILY_RUNS`!
        if !is_manual {
            let today = Local::now().format("%Y-%m-%d").to_string();
            if st.last_dream_date != today {
                st.last_dream_date = today;
                st.dream_runs_today = 0;
            }
            if st.dream_runs_today >= DREAM_MAX_DAILY_RUNS {
                return Ok(OrganizeResult {
                    ok: false,
                    changes: 0,
                    message: "今日自动整理次数已达上限".to_string(),
                });
            }
            st.dream_runs_today = st.dream_runs_today.saturating_add(1);
            // P1-07: propagate quota reservation save error instead of ignoring it
            save_memory_state_in(&dir, &st)?;
        }

        // P0-02: sanitize all outbound memory context before sending to remote Planner
        let mut mem_txt = String::new();
        mem_txt.push_str("【现有用户偏好】\n");
        for p in prefs.iter().take(20) {
            mem_txt.push_str(&format!(
                "- [id={}] {} (status={:?}, userLocked={})\n",
                p.id,
                sanitize_free_text(&p.content, 120),
                p.status,
                p.user_locked
            ));
        }
        mem_txt.push_str("\n【待整理应用经验】\n");
        for k in &focused {
            if let Some(pb) = books.get(k) {
                mem_txt.push_str(&format!("应用「{}」：\n", sanitize_free_text(k, 40)));
                for e in &pb.experiences {
                    mem_txt.push_str(&format!(
                        "  - [id={}] {} | 前提:{} | 成功:{} 失败:{} 连败:{} | 状态:{:?} | userLocked:{}\n",
                        e.id,
                        sanitize_free_text(&e.content, 120),
                        sanitize_free_text(&e.precondition, 80),
                        e.success_count,
                        e.fail_count,
                        e.consecutive_fails,
                        e.status,
                        e.user_locked
                    ));
                }
            }
        }
        if !wfs.is_empty() {
            mem_txt.push_str("\n【现有常用流程】\n");
            for w in wfs.iter().take(12) {
                let clean_steps: Vec<String> = w
                    .steps
                    .iter()
                    .map(|s| sanitize_free_text(s, 80))
                    .collect();
                mem_txt.push_str(&format!(
                    "- [id={}] {} (userLocked={}) -> {}\n",
                    w.id,
                    sanitize_free_text(&w.title, 80),
                    w.user_locked,
                    clean_steps.join(" → ")
                ));
            }
        }

        (
            st.memory_revision,
            st.forget_epoch,
            mem_txt,
            traces,
            focused,
            dirty_ts,
        )
    };

    // Abort immediately if a task started, stop_generation changed, or privacy shield toggled (even briefly, P1-07)
    let preempted = || {
        let rt = agent.snapshot();
        rt.active
            || rt.pending_prompt.is_some()
            || privacy_shield.load(Ordering::Acquire)
            || agent.privacy_shield_epoch() != priv_epoch_before
            || agent.current_stop_generation() != gen_before
            || (!is_manual && !app.state::<AppState>().config.lock().unwrap().auto_learning)
    };

    if preempted() {
        return Ok(OrganizeResult {
            ok: false,
            changes: 0,
            message: "已让路给当前任务或隐私保护".to_string(),
        });
    }

    let system_prompt = "你是 LiteSkydive 的记忆整理模型（Dreaming）。\n\
        输入：已有记忆与近期脱敏执行证据（仅文本，无实时桌面操作权限）。\n\
        目标：在保留有效知识的基础上，合并重复条目、修正与证据冲突的旧经验、补充适用前提、清理明确失效的旧条目。\n\
        红线：\n\
        1. 严禁修改、删除或合并丢失 `userLocked=true` 的用户手写记忆。\n\
        2. 严禁编造未经证据支持的结论，严禁写入固定像素坐标或绕过安全规则的内容。\n\
        3. 如果现有记忆已经清晰合理，直接返回 `{\"noOp\":true}`，不要为了整理而无意义改写！\n\
        只输出一个合法 JSON 对象：\n\
        {\"noOp\":false,\"preferencesAdd\":[],\"preferencesRemoveIds\":[],\"experiencesUpsert\":[{\"appKey\":\"...\",\"aliases\":[],\"exeNames\":[],\"content\":\"...\",\"precondition\":\"\",\"expectedSignal\":\"\",\"hasDirectEvidence\":true,\"replaceId\":null,\"evidenceSummary\":\"跨任务整理归纳\"}],\"experiencesRemoveIds\":[{\"appKey\":\"...\",\"id\":\"...\"}],\"workflowsUpsert\":[],\"userFeedbackHint\":null}";

    let compacted = compact_traces_for_dreaming(&eligible_traces);
    let user_text = format!(
        "{}\n\n【近期脱敏任务证据（最多 {} 条）】\n{}",
        memory_block, DREAM_MAX_TRACES_IN_PROMPT, compacted.text
    );

    let timeout_secs = if is_manual {
        DREAM_MANUAL_TIMEOUT_SECS
    } else {
        DREAM_AUTO_TIMEOUT_SECS
    };
    let model_label = if cfg.planner_model.trim().is_empty() {
        "规划模型"
    } else {
        cfg.planner_model.trim()
    };
    emit_organize_progress(
        app,
        is_manual,
        "requesting",
        format!("正在调用 {model_label} 梳理记忆，预计需 5~25 秒…"),
    );

    let role_name = if is_manual {
        "dreaming_manual"
    } else {
        "dreaming_auto"
    };
    let max_daily_cost = cfg.max_daily_cost_cny;
    let outcome = planner::execute_text_role_call_detailed::<MemoryPatchProposal, _>(
        cfg,
        role_name,
        system_prompt,
        &user_text,
        DREAM_MAX_TOKENS,
        timeout_secs,
        Some(&privacy_shield),
        || {
            // P0-01: enforce privacy epoch, task preemption, auto_learning toggle, and daily budget BEFORE every retry!
            if privacy_shield.load(Ordering::Acquire)
                || agent.privacy_shield_epoch() != priv_epoch_before
            {
                return Some(planner::TextRoleError::PrivacyShielded);
            }
            let rt = agent.snapshot();
            if rt.active
                || rt.pending_prompt.is_some()
                || agent.current_stop_generation() != gen_before
                || (!is_manual && !app.state::<AppState>().config.lock().unwrap().auto_learning)
            {
                return Some(planner::TextRoleError::Preempted);
            }
            if max_daily_cost > 0.0
                && telemetry::load_usage_stats().today_cost_cny >= max_daily_cost
            {
                return Some(planner::TextRoleError::BudgetExceeded);
            }
            None
        },
    )
    .await;

    let out = match outcome {
        Ok(o) => o,
        Err(err) => {
            let msg = err.user_message(&cfg.planner_model);
            tracing::warn!(
                role = role_name,
                is_manual = is_manual,
                provider = %cfg.planner_provider,
                model = %cfg.planner_model,
                error_kind = err.kind_label(),
                "记忆整理调用规划模型失败（已有记忆已完整保留）"
            );
            return Ok(OrganizeResult {
                ok: false,
                changes: 0,
                message: msg,
            });
        }
    };

    if let Some(u) = out.usage {
        let (snap, _) = telemetry::record_model_usage_with_category(
            "learning",
            &cfg.planner_provider,
            &cfg.planner_model,
            u.input_tokens,
            u.output_tokens,
        );
        let _ = app.emit("usage-updated", &snap);
    }

    // P1-07: Yield immediately if ANY new task ran/started, privacy shield enabled, or auto_learning turned off!
    if preempted() {
        return Ok(OrganizeResult {
            ok: false,
            changes: 0,
            message: "任务已启动或设置变更，本次后台整理已自动取消".to_string(),
        });
    }

    let Some(proposal) = out.data else {
        return Ok(OrganizeResult {
            ok: false,
            changes: 0,
            message: planner::TextRoleError::InvalidJson.user_message(&cfg.planner_model),
        });
    };

    emit_organize_progress(
        app,
        is_manual,
        "committing",
        "正在校验并安全保存整理结果…",
    );

    // P1-02: preserve actual oldest INCLUDED evidence trace timestamp instead of `now_ms()`
    let evidence_ts = compacted.oldest_finished_at;

    let report = if proposal.no_op {
        crate::memory::learner::CommitReport::default()
    } else {
        commit_patch_in(
            &dir,
            &proposal,
            CommitOptions {
                source: ExperienceSource::Consolidated,
                allow_modify_user_locked: false,
                expected_forget_epoch: Some(snapshot_forget),
                expected_memory_revision: Some(snapshot_rev),
                trace_id: None,
                trace_finished_at: evidence_ts,
                bypass_anti_resurrection: false,
            },
        )?
    };

    if report.skipped_due_to_conflict {
        return Ok(OrganizeResult {
            ok: false,
            changes: 0,
            message: "整理期间记忆已更新，已安全放弃旧结果".to_string(),
        });
    }

    // P1-01, P1-02, P1-07 & P2-01: mark actually included traces as consumed FIRST, then reconcile
    // each focused dirty app against real on-disk trace availability (keeping valid out-of-window
    // traces & transient IO errors, while clearing consumed or permanently-unavailable/pruned traces
    // so idle Dreaming never loops on phantom IDs!).
    {
        let _g = io_lock().lock().unwrap();
        if let Ok(mut st) = load_memory_state_in(&dir) {
            st.last_dream_at = now_ms();
            for tid in &compacted.included_trace_ids {
                st.mark_trace_consumed(tid);
            }
            let traces_dir = dir.join("traces");
            for k in &focused_apps {
                if let Some(snap_ts) = dirty_ts_snapshot.get(k) {
                    reconcile_dirty_app_after_dreaming(
                        &traces_dir,
                        &mut st,
                        k,
                        *snap_ts,
                        &compacted.unincluded_apps,
                    );
                }
            }
            let _ = save_memory_state_in(&dir, &st);
        }
    }

    let message = if report.applied_changes > 0 {
        format!("整理完成，已优化 {} 条记忆", report.applied_changes)
    } else {
        "整理完成，现有记忆已经很整洁，无需改动".to_string()
    };

    Ok(OrganizeResult {
        ok: true,
        changes: report.applied_changes,
        message,
    })
}

fn try_load_eligible_trace(
    path: &Path,
    st: &MemoryState,
    focused_apps: &[String],
    seen_ids: &mut HashSet<String>,
) -> Option<crate::memory::learning_trace::LearningTrace> {
    let tr = load_sanitized_trace_from_dir(path)?;
    if seen_ids.contains(&tr.task_id) {
        return None;
    }
    // P1-02: skip already-consumed traces (including traces whose derived experience was deleted)
    if st.consumed_trace_ids.iter().any(|c| c == &tr.task_id) {
        return None;
    }
    if is_trace_forgotten_for_involved_apps(st, tr.finished_at, None, &tr.involved_apps) {
        return None;
    }
    let app_hit = focused_apps.is_empty()
        || tr.involved_apps.iter().any(|a| {
            focused_apps
                .iter()
                .any(|f| f.eq_ignore_ascii_case(a))
        });
    if !app_hit {
        return None;
    }
    seen_ids.insert(tr.task_id.clone());
    Some(tr)
}

/// Collects up to 6 eligible sanitized traces for Dreaming (P1-01):
/// 1. Directly loads unconsumed `dirty_apps[app_key].trace_ids` for `focused_apps` FIRST (newest
///    first), so a valid dirty trace buried behind >24 newer traces of other apps is ALWAYS found
///    and consumed on the first pass!
/// 2. Supplements remaining slots from the 24 most recently modified trace directories.
fn collect_eligible_traces_for_dreaming(
    traces_dir: &Path,
    st: &MemoryState,
    focused_apps: &[String],
) -> Vec<crate::memory::learning_trace::LearningTrace> {
    let mut out = Vec::new();
    let mut seen_ids = HashSet::new();

    // Phase 1: direct targeted lookup of focused dirty apps' recorded trace IDs
    for app_key in focused_apps {
        if let Some(marker) = st.dirty_apps.get(app_key) {
            for tid in marker.trace_ids.iter().rev() {
                if !is_safe_trace_id_segment(tid)
                    || seen_ids.contains(tid)
                    || st.consumed_trace_ids.iter().any(|c| c == tid)
                {
                    continue;
                }
                let direct_path = traces_dir.join(tid);
                if let Some(tr) = try_load_eligible_trace(&direct_path, st, focused_apps, &mut seen_ids)
                {
                    out.push(tr);
                    if out.len() >= 6 {
                        return out;
                    }
                }
            }
        }
    }

    // Phase 2: supplement from the 24 most recent trace directories on disk
    let Ok(entries) = std::fs::read_dir(traces_dir) else {
        return out;
    };
    let mut dirs: Vec<(std::time::SystemTime, PathBuf)> = entries
        .filter_map(|e| e.ok())
        .filter(|e| e.path().is_dir())
        .map(|e| {
            let mtime = e
                .metadata()
                .and_then(|m| m.modified())
                .unwrap_or(std::time::UNIX_EPOCH);
            (mtime, e.path())
        })
        .collect();
    dirs.sort_by(|a, b| b.0.cmp(&a.0));

    for (_, path) in dirs.into_iter().take(24) {
        if let Some(tr) = try_load_eligible_trace(&path, st, focused_apps, &mut seen_ids) {
            out.push(tr);
            if out.len() >= 6 {
                break;
            }
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn auto_dream_enforces_idle_cooldown_daily_cap_and_dirty_value() {
        let now = 10_000_000;
        let mut st = MemoryState {
            last_task_ended_at: now - 5 * 60 * 1000,
            ..Default::default()
        };

        // No dirty apps -> None
        assert!(select_auto_dream_target(true, true, false, false, DREAM_IDLE_MIN_MS + 1, now, 0.0, 20.0, &st).is_none());

        // Add dirty app with only 1 trace and no conflict -> not worth dreaming yet
        st.dirty_apps.insert(
            "Excel".to_string(),
            DirtyAppMarker {
                trace_ids: vec!["t1".to_string()],
                distinct_signals: vec!["explore".to_string()],
                has_conflict_or_demoted: false,
                updated_at: now,
            },
        );
        assert!(select_auto_dream_target(true, true, false, false, DREAM_IDLE_MIN_MS + 1, now, 0.0, 20.0, &st).is_none());

        // Reaching 3 traces with only 1 identical signal -> still NOT diverse enough (P1-07)
        st.dirty_apps.get_mut("Excel").unwrap().trace_ids =
            vec!["t1".to_string(), "t2".to_string(), "t3".to_string()];
        assert!(select_auto_dream_target(true, true, false, false, DREAM_IDLE_MIN_MS + 1, now, 0.0, 20.0, &st).is_none());

        // Adding a second distinct signal -> eligible!
        st.dirty_apps.get_mut("Excel").unwrap().distinct_signals.push("steer".to_string());
        assert_eq!(
            select_auto_dream_target(true, true, false, false, DREAM_IDLE_MIN_MS + 1, now, 0.0, 20.0, &st).as_deref(),
            Some("Excel")
        );

        // Human idle too short -> blocked
        assert!(select_auto_dream_target(true, true, false, false, 60_000, now, 0.0, 20.0, &st).is_none());
        // Active task -> blocked
        assert!(select_auto_dream_target(true, true, true, false, DREAM_IDLE_MIN_MS + 1, now, 0.0, 20.0, &st).is_none());
        // Privacy shield -> blocked
        assert!(select_auto_dream_target(true, true, false, true, DREAM_IDLE_MIN_MS + 1, now, 0.0, 20.0, &st).is_none());
        // Daily budget exceeded -> blocked
        assert!(select_auto_dream_target(true, true, false, false, DREAM_IDLE_MIN_MS + 1, now, 20.5, 20.0, &st).is_none());
        // Daily dream run cap reached -> blocked
        st.last_dream_date = Local::now().format("%Y-%m-%d").to_string();
        st.dream_runs_today = DREAM_MAX_DAILY_RUNS;
        assert!(select_auto_dream_target(true, true, false, false, DREAM_IDLE_MIN_MS + 1, now, 0.0, 20.0, &st).is_none());
    }

    #[test]
    fn compact_traces_caps_count_steps_and_char_budget() {
        use crate::memory::learning_trace::{LearningTrace, SanitizedStep};
        let mut traces = Vec::new();
        for i in 0..8 {
            let mut steps = Vec::new();
            for s in 1..=30 {
                steps.push(SanitizedStep {
                    step: s,
                    app: "Excel".to_string(),
                    action_kind: "click".to_string(),
                    action_summary: format!("click_item_{s}"),
                    reason: "测试步骤说明".to_string(),
                    guard_verdict: "allowed".to_string(),
                    receipt_code: "ok".to_string(),
                    screen_changed: true,
                });
            }
            traces.push(LearningTrace {
                task_id: format!("t-{i}"),
                finished_at: 1000 + i as i64,
                sanitized_goal: format!("导出第 {i} 份财务报表为 PDF"),
                involved_apps: vec!["Excel".to_string()],
                sanitized_steers: vec![],
                actions: steps,
                memory_usage: vec![],
                stagnation_events: 0,
                session_bypassed_ids: vec![],
                bypass_succeeded: false,
                final_outcome: "completed".to_string(),
                sanitized_summary: "已完成导出".to_string(),
            });
        }

        let compact = compact_traces_for_dreaming(&traces);
        assert!(compact.text.chars().count() <= DREAM_TRACES_CHAR_BUDGET);
        // R05: only the 4 actually-included traces are tracked for consumption, and remaining
        // traces keep their apps marked in `unincluded_apps` so `dirty_apps` is NOT prematurely cleared!
        assert_eq!(
            compact.included_trace_ids,
            vec!["t-0", "t-1", "t-2", "t-3"]
        );
        assert_eq!(compact.oldest_finished_at, 1000);
        assert!(compact.unincluded_apps.contains("excel"));
        assert!(compact.text.contains("第 0 份"));
        assert!(compact.text.contains("第 3 份"));
        assert!(!compact.text.contains("第 4 份"));

        // Oversized single trace is also strictly bounded by DREAM_TRACES_CHAR_BUDGET
        let mut huge_steps = Vec::new();
        for s in 1..=DREAM_MAX_STEPS_PER_TRACE as u32 {
            huge_steps.push(SanitizedStep {
                step: s,
                app: "HugeApp".to_string(),
                action_kind: "click".to_string(),
                action_summary: "x".repeat(700),
                reason: "r".to_string(),
                guard_verdict: "allowed".to_string(),
                receipt_code: "ok".to_string(),
                screen_changed: true,
            });
        }
        let huge = vec![LearningTrace {
            task_id: "t-huge".to_string(),
            finished_at: 2000,
            sanitized_goal: "超大单条轨迹".to_string(),
            involved_apps: vec!["HugeApp".to_string()],
            sanitized_steers: vec![],
            actions: huge_steps,
            memory_usage: vec![],
            stagnation_events: 0,
            session_bypassed_ids: vec![],
            bypass_succeeded: false,
            final_outcome: "completed".to_string(),
            sanitized_summary: "ok".to_string(),
        }];
        let huge_compact = compact_traces_for_dreaming(&huge);
        assert!(huge_compact.text.chars().count() <= DREAM_TRACES_CHAR_BUDGET);
        assert_eq!(huge_compact.included_trace_ids, vec!["t-huge"]);

        // Single-flight guard blocks concurrent re-entry and releases on drop
        {
            let g1 = DreamInFlightGuard::try_acquire(None);
            assert!(g1.is_some());
            assert!(DreamInFlightGuard::try_acquire(None).is_none());
        }
        assert!(DreamInFlightGuard::try_acquire(None).is_some());
    }

    #[test]
    fn reconcile_dirty_app_handles_available_pruned_missing_consumed_and_io_error_traces() {
        // P1-01 regression suite covering all 5 trace availability cases on a real temp directory
        let traces_dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("target")
            .join(format!("test_dream_reconcile_{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&traces_dir).unwrap();

        let write_valid_trace = |tid: &str, app: &str| {
            let td = traces_dir.join(tid);
            std::fs::create_dir_all(&td).unwrap();
            let meta = serde_json::json!({
                "taskId": tid,
                "goal": "测试任务",
                "controllerProvider": "bailian",
                "controllerModel": "qwen",
                "controllerProtocol": "ws",
                "plannerModel": null,
                "screenWidth": 1920,
                "screenHeight": 1080,
                "startedAt": 1000,
                "finishedAt": 2000,
                "finalStatus": "completed",
                "totalSteps": 3,
                "totalDurationMs": 1000,
                "totalTokens": 100,
                "estimatedCostCny": 0.01,
                "learningEligible": true,
                "privacyTouched": false,
                "involvedApps": [app],
                "memoryUsage": []
            });
            std::fs::write(td.join("meta.json"), meta.to_string()).unwrap();
        };

        // Valid trace on disk outside the candidate scan window
        write_valid_trace("t-valid-outside-scan", "AppOutOfWindow");

        // Simulated transient IO error: create `meta.json` as a directory so read_to_string fails
        // with non-NotFound IO error (PermissionDenied / IsADirectory)
        std::fs::create_dir_all(traces_dir.join("t-io-err").join("meta.json")).unwrap();

        let mut st = MemoryState {
            consumed_trace_ids: vec!["t-consumed".to_string()],
            ..Default::default()
        };

        // Case 1: trace recording disabled -> empty trace_ids with dirty signal (after noOp)
        st.dirty_apps.insert(
            "AppNoRecording".to_string(),
            DirtyAppMarker {
                trace_ids: vec![],
                distinct_signals: vec!["steer".to_string()],
                has_conflict_or_demoted: true,
                updated_at: 1000,
            },
        );
        // Case 2: trace pruned by max_stored_traces rolling retention (NotFound on disk)
        st.dirty_apps.insert(
            "AppPruned".to_string(),
            DirtyAppMarker {
                trace_ids: vec!["t-pruned-gone".to_string()],
                distinct_signals: vec!["explore".to_string()],
                has_conflict_or_demoted: true,
                updated_at: 1000,
            },
        );
        // Case 3: valid unconsumed trace still exists on disk outside scan window
        st.dirty_apps.insert(
            "AppOutOfWindow".to_string(),
            DirtyAppMarker {
                trace_ids: vec!["t-valid-outside-scan".to_string()],
                distinct_signals: vec!["explore".to_string()],
                has_conflict_or_demoted: true,
                updated_at: 1000,
            },
        );
        // Case 4: all recorded trace_ids already consumed
        st.dirty_apps.insert(
            "AppConsumed".to_string(),
            DirtyAppMarker {
                trace_ids: vec!["t-consumed".to_string()],
                distinct_signals: vec!["steer".to_string()],
                has_conflict_or_demoted: true,
                updated_at: 1000,
            },
        );
        // Case 5: transient non-NotFound IO error must conservatively KEEP dirty marker
        st.dirty_apps.insert(
            "AppIoErr".to_string(),
            DirtyAppMarker {
                trace_ids: vec!["t-io-err".to_string()],
                distinct_signals: vec!["steer".to_string()],
                has_conflict_or_demoted: true,
                updated_at: 1000,
            },
        );

        let empty_unincluded = HashSet::new();
        for app in [
            "AppNoRecording",
            "AppPruned",
            "AppOutOfWindow",
            "AppConsumed",
            "AppIoErr",
        ] {
            reconcile_dirty_app_after_dreaming(&traces_dir, &mut st, app, 1000, &empty_unincluded);
        }

        // Recording-off, pruned, and consumed apps are cleanly cleared (no infinite paid Dreaming loop!)
        assert!(!st.dirty_apps.contains_key("AppNoRecording"));
        assert!(!st.dirty_apps.contains_key("AppPruned"));
        assert!(!st.dirty_apps.contains_key("AppConsumed"));
        // Pruned trace MUST NOT be fabricated into consumed_trace_ids
        assert!(!st.consumed_trace_ids.iter().any(|c| c == "t-pruned-gone"));
        // Valid out-of-window trace and transient IO error MUST keep dirty markers intact
        assert!(st.dirty_apps.contains_key("AppOutOfWindow"));
        assert!(!st
            .consumed_trace_ids
            .iter()
            .any(|c| c == "t-valid-outside-scan"));
        assert!(st.dirty_apps.contains_key("AppIoErr"));

        let _ = std::fs::remove_dir_all(&traces_dir);
    }

    #[test]
    fn direct_dirty_trace_lookup_finds_25th_trace_and_clears_marker_in_one_pass() {
        // P1-01 regression: 25 traces on disk where AppTarget's only valid trace is buried at
        // position #25 behind 24 newer AppOther traces -> Pass 1 MUST directly find, compact,
        // consume, and clear AppTarget's dirty marker so Pass 2 triggers ZERO redundant Dreaming!
        let traces_dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("target")
            .join(format!("test_dream_25th_{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&traces_dir).unwrap();

        let write_trace = |tid: &str, apps: &[&str], finished_at: i64| {
            let td = traces_dir.join(tid);
            std::fs::create_dir_all(&td).unwrap();
            let meta = serde_json::json!({
                "taskId": tid,
                "goal": format!("任务 {tid}"),
                "controllerProvider": "bailian",
                "controllerModel": "qwen",
                "controllerProtocol": "ws",
                "plannerModel": null,
                "screenWidth": 1920,
                "screenHeight": 1080,
                "startedAt": finished_at - 1000,
                "finishedAt": finished_at,
                "finalStatus": "completed",
                "totalSteps": 3,
                "totalDurationMs": 1000,
                "totalTokens": 100,
                "estimatedCostCny": 0.01,
                "learningEligible": true,
                "privacyTouched": false,
                "involvedApps": apps,
                "memoryUsage": []
            });
            std::fs::write(td.join("meta.json"), meta.to_string()).unwrap();
        };

        // Create target trace FIRST (oldest mtime), then 24 newer traces for AppOther
        write_trace("t-target-25th", &["AppTarget"], 2000);
        // Ensure newer traces have strictly >= mtime
        std::thread::sleep(Duration::from_millis(20));
        for i in 1..=24 {
            write_trace(&format!("t-other-{i:02}"), &["AppOther"], 2000 + i as i64 * 10);
        }

        let now = 10_000_000;
        let mut st = MemoryState {
            last_task_ended_at: now - 5 * 60 * 1000,
            ..Default::default()
        };
        st.dirty_apps.insert(
            "AppTarget".to_string(),
            DirtyAppMarker {
                trace_ids: vec!["t-target-25th".to_string()],
                distinct_signals: vec!["steer".to_string()],
                has_conflict_or_demoted: true,
                updated_at: 2000,
            },
        );

        // Pass 1: scheduler selects AppTarget
        let target_1 = select_auto_dream_target(
            true,
            true,
            false,
            false,
            DREAM_IDLE_MIN_MS + 1,
            now,
            0.0,
            20.0,
            &st,
        );
        assert_eq!(target_1.as_deref(), Some("AppTarget"));

        // Direct dirty lookup MUST find the 25th trace despite 24 newer other-app traces
        let focused = vec!["AppTarget".to_string()];
        let eligible = collect_eligible_traces_for_dreaming(&traces_dir, &st, &focused);
        assert_eq!(eligible.len(), 1);
        assert_eq!(eligible[0].task_id, "t-target-25th");

        let compacted = compact_traces_for_dreaming(&eligible);
        assert_eq!(compacted.included_trace_ids, vec!["t-target-25th"]);

        // Simulate Dreaming noOp completion -> consume included trace + reconcile dirty marker
        for tid in &compacted.included_trace_ids {
            st.mark_trace_consumed(tid);
        }
        reconcile_dirty_app_after_dreaming(
            &traces_dir,
            &mut st,
            "AppTarget",
            2000,
            &compacted.unincluded_apps,
        );
        assert!(st.consumed_trace_ids.iter().any(|c| c == "t-target-25th"));
        assert!(!st.dirty_apps.contains_key("AppTarget"));

        // Pass 2: scheduler MUST NOT pick AppTarget again (0 redundant paid calls!)
        let target_2 = select_auto_dream_target(
            true,
            true,
            false,
            false,
            DREAM_IDLE_MIN_MS + 1,
            now + 600_000,
            0.0,
            20.0,
            &st,
        );
        assert!(target_2.is_none());

        let _ = std::fs::remove_dir_all(&traces_dir);
    }

    #[test]
    fn forgotten_cross_app_trace_is_pruned_without_fabricating_consumption() {
        // P1-01 regression: trace involves [AppA, AppB], user later forgets AppB ->
        // collect skips it AND reconcile prunes it from AppA's dirty marker WITHOUT fabricating
        // into consumed_trace_ids!
        let traces_dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("target")
            .join(format!("test_dream_cross_forget_{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&traces_dir).unwrap();

        let td = traces_dir.join("t-cross-ab");
        std::fs::create_dir_all(&td).unwrap();
        let meta = serde_json::json!({
            "taskId": "t-cross-ab",
            "goal": "把 A 内容发到 B",
            "controllerProvider": "bailian",
            "controllerModel": "qwen",
            "controllerProtocol": "ws",
            "plannerModel": null,
            "screenWidth": 1920,
            "screenHeight": 1080,
            "startedAt": 1000,
            "finishedAt": 2000,
            "finalStatus": "completed",
            "totalSteps": 4,
            "totalDurationMs": 1000,
            "totalTokens": 100,
            "estimatedCostCny": 0.01,
            "learningEligible": true,
            "privacyTouched": false,
            "involvedApps": ["AppA", "AppB"],
            "memoryUsage": []
        });
        std::fs::write(td.join("meta.json"), meta.to_string()).unwrap();

        let mut st = MemoryState::default();
        st.app_forgotten_before_ts.insert("AppB".to_string(), 3000);
        st.dirty_apps.insert(
            "AppA".to_string(),
            DirtyAppMarker {
                trace_ids: vec!["t-cross-ab".to_string()],
                distinct_signals: vec!["steer".to_string()],
                has_conflict_or_demoted: true,
                updated_at: 2000,
            },
        );

        let focused = vec!["AppA".to_string()];
        // Candidate collector respects AppB's forget watermark
        assert!(collect_eligible_traces_for_dreaming(&traces_dir, &st, &focused).is_empty());
        // Not a transient IO error (permanently forgotten)
        assert!(!focused_apps_have_transient_trace_io_error(
            &traces_dir,
            &st,
            &focused
        ));

        // Reconciler uses the exact same unified forget predicate -> clears AppA cleanly
        let empty_unincluded = HashSet::new();
        reconcile_dirty_app_after_dreaming(&traces_dir, &mut st, "AppA", 2000, &empty_unincluded);
        assert!(!st.dirty_apps.contains_key("AppA"));
        assert!(!st.consumed_trace_ids.iter().any(|c| c == "t-cross-ab"));

        let _ = std::fs::remove_dir_all(&traces_dir);
    }
}
