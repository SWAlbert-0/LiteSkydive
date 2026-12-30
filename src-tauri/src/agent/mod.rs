pub mod executor;
pub mod guard;
pub mod runner;

use serde::{Deserialize, Serialize};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use crate::config::AppConfig;
use crate::platform::input::{release_all_held_keys, CursorTrail};

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct UserPromptOption {
    pub id: String,
    pub label: String,
    #[serde(default = "default_secondary")]
    pub style: String, // "primary" | "secondary" | "danger"
}

fn default_secondary() -> String {
    "secondary".to_string()
}

/// Unified on-screen prompt card covering high-risk confirmation, privacy shield hits,
/// content filter pauses, budget limits, and `ask_user`.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct UserPromptCard {
    pub id: String,
    pub kind: String, // "confirmation" | "privacy" | "content_filter" | "budget" | "ask_user"
    pub title: String,
    pub detail: String,
    pub risk_level: String, // "high" | "medium" | "info"
    pub options: Vec<UserPromptOption>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TaskStepLog {
    pub step: u32,
    pub action: String,
    pub reason: String,
    pub latency_ms: u64,
    pub status: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RuntimeState {
    pub active: bool,
    pub task_id: Option<u64>,
    pub revision: u64,
    pub stop_generation: u64,
    pub pause_reason: Option<String>, // "typing" | "mouse" | "manual" | "privacy" | "confirmation" | "content_filter" | "budget"
    pub command_bar_open: bool,
    pub is_elevated: bool,
    pub restricted_input: bool,
    pub privacy_shield: bool,
    pub current_task: Option<String>,
    pub last_outcome: Option<String>, // "completed" | "failed" | "stopped" | "blocked"
    pub status_message: String,
    pub planner_wait_message: Option<String>,
    pub last_steps: Vec<TaskStepLog>,
    pub pending_prompt: Option<UserPromptCard>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct HighlightBox {
    pub x: f64,
    pub y: f64,
    pub width: f64,
    pub height: f64,
    pub label: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct OverlayDirective {
    pub active: bool,
    pub cursor_x: Option<f64>,
    pub cursor_y: Option<f64>,
    pub cursor_trail: Option<CursorTrail>,
    pub click_ripple: bool,
    pub highlight_box: Option<HighlightBox>,
    pub subtitle: Option<String>,
    pub cursor_color: String,
    pub show_edge_glow: bool,
    pub show_subtitles: bool,
    #[serde(default = "default_subtitle_pos")]
    pub subtitle_position: String,
    pub opacity: f32,
}

fn default_subtitle_pos() -> String {
    "below_pill".to_string()
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PointerTrailPayload {
    pub trail: CursorTrail,
    pub click_ripple: bool,
}

impl OverlayDirective {
    pub fn inactive_from_config(cfg: &AppConfig) -> Self {
        Self {
            active: false,
            cursor_x: None,
            cursor_y: None,
            cursor_trail: None,
            click_ripple: false,
            highlight_box: None,
            subtitle: None,
            cursor_color: cfg.cursor_color.clone(),
            show_edge_glow: cfg.show_edge_glow,
            show_subtitles: cfg.show_subtitles,
            subtitle_position: cfg.subtitle_position.clone(),
            opacity: cfg.overlay_opacity,
        }
    }
}

pub struct AgentController {
    revision: AtomicU64,
    stop_generation: AtomicU64,
    next_task_id: AtomicU64,
    /// Tracks whether the user is currently focused/typing in the floating pill input,
    /// independent of `pause_reason` (prevents idle auto-resume after mouse->typing transition, P0-04).
    user_typing: AtomicBool,
    /// Monotonic counter incremented ONLY on external interruptions (takeover, typing, privacy, steer, stop),
    /// NOT on `resolve_prompt` — lets high-risk approval detect intervening interruptions cleanly.
    interruption_seq: AtomicU64,
    /// Lock-free mirror of `state.privacy_shield` shared with `ModelSession` transport writers (P0-03).
    privacy_shield_atomic: Arc<AtomicBool>,
    /// Tracks the most recently finished task ID so async post-task Learner hints ONLY update
    /// the pill if no newer task has started or stopped since (DESIGN.md §6.7).
    last_finished_task_id: AtomicU64,
    /// Per-task irreversible privacy latch (P0-01): every new task gets a fresh `Arc<AtomicBool>`
    /// so starting Task B can NEVER reset or race with Task A's final privacy check!
    current_task_privacy_latch: Mutex<Option<(u64, Arc<AtomicBool>)>>,
    /// Monotonic counter incremented every time `set_privacy_shield(true)` is called (P1-07),
    /// allowing background Dreaming to detect even a brief ON->OFF toggle mid-flight.
    privacy_shield_epoch: AtomicU64,
    state: Mutex<RuntimeState>,
}

impl AgentController {
    pub fn new(is_elevated: bool, restricted_input: bool) -> Self {
        let initial = RuntimeState {
            active: false,
            task_id: None,
            revision: 1,
            stop_generation: 1,
            pause_reason: None,
            command_bar_open: false,
            is_elevated,
            restricted_input,
            privacy_shield: false,
            current_task: None,
            last_outcome: None,
            status_message: "就绪".to_string(),
            planner_wait_message: None,
            last_steps: Vec::new(),
            pending_prompt: None,
        };
        Self {
            revision: AtomicU64::new(1),
            stop_generation: AtomicU64::new(1),
            next_task_id: AtomicU64::new(1),
            user_typing: AtomicBool::new(false),
            interruption_seq: AtomicU64::new(1),
            privacy_shield_atomic: Arc::new(AtomicBool::new(false)),
            last_finished_task_id: AtomicU64::new(0),
            current_task_privacy_latch: Mutex::new(None),
            privacy_shield_epoch: AtomicU64::new(0),
            state: Mutex::new(initial),
        }
    }

    pub fn current_revision(&self) -> u64 {
        self.revision.load(Ordering::Acquire)
    }

    pub fn current_stop_generation(&self) -> u64 {
        self.stop_generation.load(Ordering::Acquire)
    }

    pub fn privacy_shield_epoch(&self) -> u64 {
        self.privacy_shield_epoch.load(Ordering::Acquire)
    }

    /// Returns the dedicated immutable `Arc<AtomicBool>` privacy latch belonging to `task_id` (P0-01).
    pub fn task_privacy_latch(&self, task_id: u64) -> Arc<AtomicBool> {
        let guard = self.current_task_privacy_latch.lock().unwrap();
        if let Some((tid, ref flag)) = *guard {
            if tid == task_id {
                return flag.clone();
            }
        }
        // Fallback: if task already replaced, conservatively return false only for nonexistent callers
        Arc::new(AtomicBool::new(false))
    }

    pub fn is_task_privacy_touched(&self, task_id: u64) -> bool {
        let guard = self.current_task_privacy_latch.lock().unwrap();
        if let Some((tid, ref flag)) = *guard {
            if tid == task_id {
                return flag.load(Ordering::Acquire);
            }
        }
        false
    }

    /// Irreversibly latches privacy-touched for `task_id` at the detection source (P0-01).
    pub fn mark_task_privacy_touched(&self, task_id: u64) {
        let guard = self.current_task_privacy_latch.lock().unwrap();
        if let Some((tid, ref flag)) = *guard {
            if tid == task_id {
                flag.store(true, Ordering::Release);
            }
        }
    }

    pub fn interruption_seq(&self) -> u64 {
        self.interruption_seq.load(Ordering::Acquire)
    }

    pub fn privacy_shield_flag(&self) -> Arc<AtomicBool> {
        self.privacy_shield_atomic.clone()
    }

    pub fn snapshot(&self) -> RuntimeState {
        self.state.lock().unwrap().clone()
    }

    pub fn set_command_bar_open(&self, open: bool) -> RuntimeState {
        let mut s = self.state.lock().unwrap();
        s.command_bar_open = open;
        s.clone()
    }

    pub fn set_planner_wait(&self, task_id: u64, msg: Option<String>) -> Option<RuntimeState> {
        let mut s = self.state.lock().unwrap();
        if !s.active || s.task_id != Some(task_id) {
            return None;
        }
        s.planner_wait_message = msg;
        Some(s.clone())
    }

    pub fn set_privacy_shield(&self, enabled: bool) -> RuntimeState {
        self.privacy_shield_atomic.store(enabled, Ordering::Release);
        let rev = self.revision.fetch_add(1, Ordering::AcqRel) + 1;
        if enabled {
            self.interruption_seq.fetch_add(1, Ordering::AcqRel);
        }
        let mut s = self.state.lock().unwrap();
        s.privacy_shield = enabled;
        s.revision = rev;
        if enabled {
            self.privacy_shield_epoch.fetch_add(1, Ordering::AcqRel);
            if s.active {
                // P0-01: latch THIS active task's dedicated Arc<AtomicBool> directly at source
                if let Some((tid, ref flag)) = *self.current_task_privacy_latch.lock().unwrap() {
                    if Some(tid) == s.task_id {
                        flag.store(true, Ordering::Release);
                    }
                }
                s.pause_reason = Some("privacy".to_string());
                s.status_message = "已开启一键隐私遮蔽，暂停画面采集与执行".to_string();
            } else {
                s.status_message = "隐私遮蔽已开启（全局停采）".to_string();
            }
        } else if s.pause_reason.as_deref() == Some("privacy") {
            s.pause_reason = Some("manual".to_string());
            s.status_message = "隐私遮蔽已关闭，点击继续或输入新指令".to_string();
        } else if !s.active {
            s.status_message = "就绪".to_string();
        }
        s.clone()
    }

    pub fn bump_revision_on_typing(&self, task_id: u64, paused: bool) -> Option<RuntimeState> {
        let mut s = self.state.lock().unwrap();
        // P1-09A: ignore delayed IPC from an old/inactive task WITHOUT clearing current task's user_typing!
        if !s.active || s.task_id != Some(task_id) {
            return None;
        }
        // P0-04: ALWAYS record independent user_typing flag even when already paused for "mouse"
        self.user_typing.store(paused, Ordering::Release);
        if paused {
            if s.pause_reason.is_none() {
                let rev = self.revision.fetch_add(1, Ordering::AcqRel) + 1;
                self.interruption_seq.fetch_add(1, Ordering::AcqRel);
                s.revision = rev;
                s.pause_reason = Some("typing".to_string());
                s.status_message = "已暂停，输入纠偏指令后回车继续".to_string();
                return Some(s.clone());
            }
        } else if s.pause_reason.as_deref() == Some("typing") {
            let rev = self.revision.fetch_add(1, Ordering::AcqRel) + 1;
            s.revision = rev;
            s.pause_reason = None;
            s.status_message = "继续执行中…".to_string();
            return Some(s.clone());
        }
        None
    }

    pub fn handle_human_takeover(&self, detail: &str) -> Option<RuntimeState> {
        let mut s = self.state.lock().unwrap();
        if !s.active || s.pause_reason.is_some() {
            return None;
        }
        let rev = self.revision.fetch_add(1, Ordering::AcqRel) + 1;
        self.interruption_seq.fetch_add(1, Ordering::AcqRel);
        s.revision = rev;
        s.pause_reason = Some("mouse".to_string());
        s.command_bar_open = true;
        s.status_message = format!("已手动接管（{detail}）");
        Some(s.clone())
    }

    /// Checks whether all 5 idle auto-resume invariants from DESIGN.md §5 are satisfied.
    pub fn try_idle_auto_resume(
        &self,
        takeover_idle_ms: u64,
        idle_elapsed_ms: u64,
        any_key_held: bool,
    ) -> Option<RuntimeState> {
        if takeover_idle_ms == 0 || any_key_held || idle_elapsed_ms < takeover_idle_ms {
            return None;
        }
        let mut s = self.state.lock().unwrap();
        // P1-09A: re-check user_typing INSIDE the mutex so concurrent bump_revision_on_typing cannot race
        if self.user_typing.load(Ordering::Acquire)
            || !s.active
            || s.privacy_shield
            || s.pending_prompt.is_some()
            || s.pause_reason.as_deref() != Some("mouse")
        {
            return None;
        }
        // P0-01: bump revision on auto-resume so any stale pre-takeover model turn is fenced out
        let rev = self.revision.fetch_add(1, Ordering::AcqRel) + 1;
        s.revision = rev;
        s.pause_reason = None;
        s.status_message = "键鼠静止，已自动继续任务并重新观察桌面…".to_string();
        Some(s.clone())
    }

    pub fn resume_task(&self, task_id: Option<u64>) -> Result<RuntimeState, String> {
        let mut s = self.state.lock().unwrap();
        if !s.active {
            return Err("当前没有可继续的运行中任务".to_string());
        }
        if let Some(tid) = task_id {
            if s.task_id != Some(tid) {
                return Err("任务已切换，无法恢复旧任务".to_string());
            }
        }
        if s.privacy_shield {
            return Err("隐私遮蔽处于开启状态，请先关闭后再继续".to_string());
        }
        if s.pending_prompt.is_some() {
            return Err("请先处理当前屏幕询问卡".to_string());
        }
        let rev = self.revision.fetch_add(1, Ordering::AcqRel) + 1;
        s.revision = rev;
        s.pause_reason = None;
        s.status_message = "已恢复执行，正在重新观察桌面…".to_string();
        Ok(s.clone())
    }

    pub fn emergency_stop(&self, reason: &str) -> RuntimeState {
        release_all_held_keys();
        let rev = self.revision.fetch_add(1, Ordering::AcqRel) + 1;
        let gen = self.stop_generation.fetch_add(1, Ordering::AcqRel) + 1;
        self.interruption_seq.fetch_add(1, Ordering::AcqRel);
        self.user_typing.store(false, Ordering::Release);
        self.last_finished_task_id.store(0, Ordering::Release);
        let mut s = self.state.lock().unwrap();
        s.active = false;
        s.task_id = None;
        s.revision = rev;
        s.stop_generation = gen;
        s.pause_reason = None;
        s.current_task = None;
        s.planner_wait_message = None;
        s.pending_prompt = None;
        s.last_outcome = Some("stopped".to_string());
        s.status_message = format!("已停止：{reason}");
        s.clone()
    }

    /// WebView-local double-Esc stop fallback with generation fence to reject stale pairs.
    pub fn window_escape_stop(&self, generation: u64) -> Option<RuntimeState> {
        let current_gen = self.stop_generation.load(Ordering::Acquire);
        if generation != current_gen {
            return None;
        }
        let s = self.state.lock().unwrap();
        if !s.active && s.pending_prompt.is_none() {
            return None;
        }
        drop(s);
        Some(self.emergency_stop("双击 Esc 急停（窗口兜底）"))
    }

    pub fn trigger_demo_prompt(&self) -> RuntimeState {
        let rev = self.revision.fetch_add(1, Ordering::AcqRel) + 1;
        let gen = self.stop_generation.fetch_add(1, Ordering::AcqRel) + 1;
        let mut s = self.state.lock().unwrap();
        s.revision = rev;
        s.stop_generation = gen;
        s.command_bar_open = true;
        s.pending_prompt = Some(UserPromptCard {
            id: uuid::Uuid::new_v4().to_string(),
            kind: "confirmation".to_string(),
            title: "高危操作确认（测试预览）".to_string(),
            detail: "准备点击【发送】按钮提交消息，请确认是否放行（也可切换到其他窗口双击 Esc 测试急停）".to_string(),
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
        });
        s.status_message = "等待人工确认（测试弹窗）".to_string();
        s.clone()
    }

    pub fn resolve_prompt(&self, id: &str, choice: &str) -> Result<RuntimeState, String> {
        let mut s = self.state.lock().unwrap();
        let Some(prompt) = s.pending_prompt.as_ref() else {
            return Err("当前没有待处理的询问卡".to_string());
        };
        if prompt.id != id {
            return Err("询问卡已过期".to_string());
        }
        let label = prompt
            .options
            .iter()
            .find(|o| o.id == choice)
            .map(|o| o.label.clone())
            .unwrap_or_else(|| choice.to_string());

        // P0-01: bump revision on prompt resolution so pre-prompt stale turns are fenced out
        let rev = self.revision.fetch_add(1, Ordering::AcqRel) + 1;
        s.revision = rev;
        s.pending_prompt = None;
        if matches!(
            s.pause_reason.as_deref(),
            Some("confirmation" | "privacy" | "budget" | "content_filter" | "manual")
        ) {
            s.pause_reason = None;
        }
        s.status_message = format!("已处理确认：{label}");
        Ok(s.clone())
    }

    pub fn is_active_task(&self, task_id: u64) -> bool {
        let s = self.state.lock().unwrap();
        s.active && s.task_id == Some(task_id)
    }

    /// Starts a new task if idle, or injects mid-task steering if a task is already active.
    /// Returns `(RuntimeState, bool_is_new_task)`.
    pub fn submit_or_steer(
        &self,
        task: String,
        cfg: &AppConfig,
    ) -> Result<(RuntimeState, bool), String> {
        let trimmed = task.trim();
        if trimmed.is_empty() {
            return Err("任务内容不能为空".to_string());
        }
        {
            let mut s = self.state.lock().unwrap();
            if s.privacy_shield {
                return Err("隐私遮蔽已开启，请先关闭后再执行任务".to_string());
            }
            if s.active && s.task_id.is_some() {
                let rev = self.revision.fetch_add(1, Ordering::AcqRel) + 1;
                self.interruption_seq.fetch_add(1, Ordering::AcqRel);
                self.user_typing.store(false, Ordering::Release);
                s.revision = rev;
                s.pause_reason = None;
                s.pending_prompt = None;
                s.status_message = format!("已注入中途纠偏：{trimmed}");
                return Ok((s.clone(), false));
            }
        }

        let is_nl_memory = crate::memory::learner::is_pure_nl_memory_command(trimmed);
        let controller_ready = is_nl_memory
            || cfg.controller_provider == "ollama"
            || cfg
                .providers
                .iter()
                .find(|p| p.id == cfg.controller_provider)
                .map(|p| !p.api_key.trim().is_empty())
                .unwrap_or(false);
        if !controller_ready {
            return Err(format!(
                "主控服务商 {} 尚未配置 API Key，请先在设置页填写",
                cfg.controller_provider
            ));
        }

        let rev = self.revision.fetch_add(1, Ordering::AcqRel) + 1;
        let gen = self.stop_generation.fetch_add(1, Ordering::AcqRel) + 1;
        let tid = self.next_task_id.fetch_add(1, Ordering::AcqRel);
        self.user_typing.store(false, Ordering::Release);
        self.last_finished_task_id.store(0, Ordering::Release);
        // P0-01: allocate a brand-new per-task Arc<AtomicBool> — never mutates any previous task's latch!
        *self.current_task_privacy_latch.lock().unwrap() =
            Some((tid, Arc::new(AtomicBool::new(false))));
        let mut s = self.state.lock().unwrap();
        s.active = true;
        s.task_id = Some(tid);
        s.revision = rev;
        s.stop_generation = gen;
        s.pause_reason = None;
        s.pending_prompt = None;
        s.planner_wait_message = if is_nl_memory {
            Some("正在梳理记忆…".to_string())
        } else {
            None
        };
        s.current_task = Some(trimmed.to_string());
        s.last_outcome = None;
        s.last_steps.clear();
        s.status_message = if is_nl_memory {
            "正在处理记忆请求…".to_string()
        } else {
            format!(
                "正在连接 {} ({}) …",
                cfg.controller_model, cfg.controller_provider
            )
        };
        Ok((s.clone(), true))
    }

    pub fn record_step(
        &self,
        task_id: u64,
        step: TaskStepLog,
        status_message: String,
    ) -> Option<RuntimeState> {
        let mut s = self.state.lock().unwrap();
        if !s.active || s.task_id != Some(task_id) {
            return None;
        }
        s.last_steps.push(step);
        if s.last_steps.len() > 20 {
            let drain = s.last_steps.len() - 20;
            s.last_steps.drain(0..drain);
        }
        s.status_message = status_message;
        Some(s.clone())
    }

    pub fn pause_with_prompt(
        &self,
        task_id: u64,
        reason: &str,
        card: UserPromptCard,
    ) -> Option<RuntimeState> {
        let mut s = self.state.lock().unwrap();
        if !s.active || s.task_id != Some(task_id) {
            return None;
        }
        let rev = self.revision.fetch_add(1, Ordering::AcqRel) + 1;
        s.revision = rev;
        s.pause_reason = Some(reason.to_string());
        s.command_bar_open = true;
        s.status_message = card.title.clone();
        s.pending_prompt = Some(card);
        Some(s.clone())
    }

    pub fn pause_manual(&self, task_id: u64, detail: &str) -> RuntimeState {
        let mut s = self.state.lock().unwrap();
        if s.active && s.task_id == Some(task_id) {
            let rev = self.revision.fetch_add(1, Ordering::AcqRel) + 1;
            s.revision = rev;
            s.pause_reason = Some("manual".to_string());
            s.command_bar_open = true;
            s.status_message = format!("已暂停：{detail}");
        }
        s.clone()
    }

    pub fn finish_task(&self, task_id: u64, outcome: &str, summary: &str) -> RuntimeState {
        let mut should_release_keys = false;
        let snapshot = {
            let mut s = self.state.lock().unwrap();
            if s.task_id == Some(task_id) {
                should_release_keys = true;
                let rev = self.revision.fetch_add(1, Ordering::AcqRel) + 1;
                self.user_typing.store(false, Ordering::Release);
                self.last_finished_task_id.store(task_id, Ordering::Release);
                s.revision = rev;
                s.active = false;
                s.task_id = None;
                s.pause_reason = None;
                s.pending_prompt = None;
                s.planner_wait_message = None;
                s.current_task = None;
                s.last_outcome = Some(outcome.to_string());
                s.status_message = summary.to_string();
            }
            s.clone()
        };
        // P1-01: ONLY release keys if THIS task was still the active owner
        if should_release_keys {
            release_all_held_keys();
        }
        snapshot
    }

    /// Appends a gentle post-task memory feedback hint ONLY if no new task has started and the
    /// pill still displays `task_id`. Returns `(revision, updated_status_message)` for emitting a
    /// lightweight `"memory-hint"` event WITHOUT calling `broadcast_runtime_state` / `sync_hook_arming` (P0-04).
    pub fn append_memory_hint_if_same_task(
        &self,
        task_id: u64,
        hint: &str,
    ) -> Option<(u64, String)> {
        let mut s = self.state.lock().unwrap();
        if s.active || self.last_finished_task_id.load(Ordering::Acquire) != task_id {
            return None;
        }
        if !s.status_message.contains(hint) {
            s.status_message = format!("{} · {}", s.status_message, hint);
        }
        Some((s.revision, s.status_message.clone()))
    }

    pub fn fail_task(&self, task_id: u64, error: &str) -> RuntimeState {
        let mut should_release_keys = false;
        let snapshot = {
            let mut s = self.state.lock().unwrap();
            if s.task_id == Some(task_id) {
                should_release_keys = true;
                let rev = self.revision.fetch_add(1, Ordering::AcqRel) + 1;
                self.user_typing.store(false, Ordering::Release);
                s.revision = rev;
                s.active = false;
                s.task_id = None;
                s.pause_reason = None;
                s.pending_prompt = None;
                s.planner_wait_message = None;
                s.current_task = None;
                s.last_outcome = Some("failed".to_string());
                s.status_message = error.to_string();
            }
            s.clone()
        };
        if should_release_keys {
            release_all_held_keys();
        }
        snapshot
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn revision_and_generation_fence_reject_stale_escape() {
        let ctrl = AgentController::new(false, false);
        let s1 = ctrl.trigger_demo_prompt();
        assert!(s1.pending_prompt.is_some());
        let old_gen = s1.stop_generation;

        // Wrong generation must be rejected
        assert!(ctrl.window_escape_stop(old_gen + 99).is_none());

        // Matching generation succeeds and clears pending prompt
        let stopped = ctrl.window_escape_stop(old_gen).expect("valid generation");
        assert!(!stopped.active);
        assert!(stopped.pending_prompt.is_none());
        assert_eq!(stopped.last_outcome.as_deref(), Some("stopped"));

        // Replaying old generation after stop is rejected
        assert!(ctrl.window_escape_stop(old_gen).is_none());
    }

    #[test]
    fn idle_auto_resume_enforces_five_safety_invariants() {
        let ctrl = AgentController::new(false, false);
        let mut cfg = AppConfig::default();
        cfg.controller_provider = "ollama".to_string();
        let (started, is_new) = ctrl.submit_or_steer("测试任务".to_string(), &cfg).unwrap();
        assert!(is_new);
        assert!(started.active);

        // Mid-task steer bumps revision and stays in same task
        let (steered, is_new2) = ctrl.submit_or_steer("改点右边".to_string(), &cfg).unwrap();
        assert!(!is_new2);
        assert_eq!(steered.task_id, started.task_id);
        assert!(steered.revision > started.revision);

        // Human takeover sets pause_reason = "mouse"
        let taken = ctrl.handle_human_takeover("移动鼠标").unwrap();
        assert_eq!(taken.pause_reason.as_deref(), Some("mouse"));

        // 1. Key still held -> must NOT resume
        assert!(ctrl.try_idle_auto_resume(1000, 1500, true).is_none());
        // 2. Idle not long enough -> must NOT resume
        assert!(ctrl.try_idle_auto_resume(1000, 500, false).is_none());
        // 3. takeoverIdleMs == 0 (manual only) -> must NOT resume
        assert!(ctrl.try_idle_auto_resume(0, 5000, false).is_none());
        // 4. All invariants satisfied -> resumes cleanly
        let resumed = ctrl.try_idle_auto_resume(1000, 1200, false).unwrap();
        assert!(resumed.pause_reason.is_none());

        // 5. Privacy shield pause must NEVER auto-resume
        ctrl.set_privacy_shield(true);
        assert!(ctrl.try_idle_auto_resume(1000, 5000, false).is_none());
    }

    #[test]
    fn manual_pause_prompt_is_atomic_and_resolved_cleanly() {
        let ctrl = AgentController::new(false, false);
        let mut cfg = AppConfig::default();
        cfg.controller_provider = "ollama".to_string();
        let (started, _) = ctrl.submit_or_steer("计算器测试".to_string(), &cfg).unwrap();
        let tid = started.task_id.unwrap();

        let card = UserPromptCard {
            id: "p1".to_string(),
            kind: "ask_user".to_string(),
            title: "重试继续".to_string(),
            detail: "测试".to_string(),
            risk_level: "medium".to_string(),
            options: vec![UserPromptOption {
                id: "continue".to_string(),
                label: "继续".to_string(),
                style: "primary".to_string(),
            }],
        };
        let paused = ctrl.pause_with_prompt(tid, "manual", card).expect("pause with prompt");
        // Both pause_reason and pending_prompt MUST be present in the same returned snapshot
        assert_eq!(paused.pause_reason.as_deref(), Some("manual"));
        assert!(paused.pending_prompt.is_some());

        let resumed = ctrl.resolve_prompt("p1", "continue").expect("resolve prompt");
        assert!(resumed.pending_prompt.is_none());
        assert!(resumed.pause_reason.is_none(), "manual pause_reason must be cleared on resolve");
        assert!(resumed.revision > paused.revision, "resolve_prompt must bump revision (P0-01)");
    }

    #[test]
    fn mouse_takeover_followed_by_pill_typing_blocks_idle_auto_resume() {
        // P0-04 regression: user clicks pill input -> mouse takeover first -> focus typing second -> 10s idle -> MUST NOT resume
        let ctrl = AgentController::new(false, false);
        let mut cfg = AppConfig::default();
        cfg.controller_provider = "ollama".to_string();
        let (started, _) = ctrl.submit_or_steer("整理文档".to_string(), &cfg).unwrap();
        let tid = started.task_id.unwrap();

        let taken = ctrl.handle_human_takeover("物理鼠标点击接管").unwrap();
        assert_eq!(taken.pause_reason.as_deref(), Some("mouse"));

        // Frontend reports input focused / typing while already paused by mouse
        let _ = ctrl.bump_revision_on_typing(tid, true);
        // Even after 10 seconds idle, must NEVER auto-resume while user_typing is true
        assert!(ctrl.try_idle_auto_resume(1000, 10_000, false).is_none());

        // Once user clears/blurs input (paused=false), idle auto-resume becomes allowed again
        let _ = ctrl.bump_revision_on_typing(tid, false);
        let resumed = ctrl.try_idle_auto_resume(1000, 1200, false).expect("resumes after blur");
        assert!(resumed.pause_reason.is_none());
        assert!(resumed.revision > taken.revision, "auto-resume must bump revision (P0-01)");

        // P1-09A regression: delayed typing IPC from an OLD task ID must NOT wipe current task's user_typing
        let _ = ctrl.handle_human_takeover("再次接管").unwrap();
        let _ = ctrl.bump_revision_on_typing(tid, true);
        let _ = ctrl.bump_revision_on_typing(tid + 999, false); // stale/wrong task_id
        assert!(
            ctrl.try_idle_auto_resume(1000, 10_000, false).is_none(),
            "stale task typing IPC must never clear active task user_typing"
        );
    }

    #[test]
    fn async_memory_hint_only_updates_matching_finished_task_and_never_overwrites_new_task() {
        let ctrl = AgentController::new(false, false);
        let mut cfg = AppConfig::default();
        cfg.controller_provider = "ollama".to_string();
        let (t1, _) = ctrl.submit_or_steer("任务一".to_string(), &cfg).unwrap();
        let tid1 = t1.task_id.unwrap();

        let _ = ctrl.finish_task(tid1, "completed", "任务一已完成");
        let (rev1, status1) = ctrl
            .append_memory_hint_if_same_task(tid1, "已记住你的默认保存位置")
            .expect("same finished task should accept hint");
        assert!(rev1 > 0);
        assert!(status1.contains("任务一已完成"));
        assert!(status1.contains("已记住你的默认保存位置"));

        // Start a second task -> late hint from task 1 MUST be ignored!
        let (t2, _) = ctrl.submit_or_steer("任务二".to_string(), &cfg).unwrap();
        let tid2 = t2.task_id.unwrap();
        assert_ne!(tid1, tid2);
        assert!(ctrl.append_memory_hint_if_same_task(tid1, "过期提示").is_none());
        assert!(!ctrl.snapshot().status_message.contains("过期提示"));

        // P0-01: quick ON->OFF privacy shield toggle latches Task 2's dedicated Arc<AtomicBool>,
        // and starting Task 3 MUST NOT clear Task 2's latch!
        let latch2 = ctrl.task_privacy_latch(tid2);
        assert!(!latch2.load(Ordering::Acquire));
        ctrl.set_privacy_shield(true);
        ctrl.set_privacy_shield(false);
        assert!(
            latch2.load(Ordering::Acquire),
            "quick ON->OFF toggle must keep task 2 latch set"
        );
        let _ = ctrl.finish_task(tid2, "completed", "任务二结束");
        let (t3, _) = ctrl.submit_or_steer("任务三".to_string(), &cfg).unwrap();
        let latch3 = ctrl.task_privacy_latch(t3.task_id.unwrap());
        assert!(!latch3.load(Ordering::Acquire), "new task 3 starts with clean latch");
        assert!(
            latch2.load(Ordering::Acquire),
            "starting task 3 must NEVER clear task 2's dedicated privacy latch"
        );
    }
}
