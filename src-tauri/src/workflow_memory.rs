//! Standalone cross-application & self-evolving workflow memory (`%APPDATA%\LiteSkydive\workflows.json`).
//! Kept strictly separate from single-app `playbooks.json` so multi-app or task-level workflows never
//! pollute per-app playbooks. Supports:
//! 1. Manual user-authored workflows and background LLM auto-distilled workflows (`auto_learned`),
//! 2. Fast-path prompt injection composed with healthy single-app `PlaybookEntry` items,
//! 3. Step-level runtime drift detection (`WorkflowRuntime`) switching back to autonomous exploration,
//! 4. Asynchronous background trajectory curation & failure reflection (`spawn_curate_workflow_from_trajectory`),
//!    which prunes detours, strips brittle coordinates, appends failure caveats without poisoning verified steps,
//!    and re-distills drifted workflows while preserving `previous_steps`.
use crate::agent::append_agent_log;
use crate::config::{config_path, AppConfig};
use crate::playbook::{
    format_playbook_block, list_playbooks, parse_review, resolve_playbook_key, MemoryHealth,
    PlaybookEntry,
};
use crate::usage::{extract_http_usage, record_llm_usage};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

fn default_true() -> bool {
    true
}

fn now_unix_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

#[derive(Debug, Clone, Serialize, Deserialize, Default, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct WorkflowEntry {
    pub id: String,
    pub title: String,
    #[serde(default)]
    pub triggers: Vec<String>,
    #[serde(default)]
    pub involved_apps: Vec<String>,
    #[serde(default)]
    pub steps: Vec<String>,
    #[serde(default)]
    pub caveats: Vec<String>,
    #[serde(default)]
    pub expected_signals: Vec<String>,
    #[serde(default)]
    pub version: u32,
    #[serde(default)]
    pub previous_steps: Vec<String>,
    #[serde(default)]
    pub auto_learned: bool,
    #[serde(default)]
    pub updated_at: u64,
    #[serde(default)]
    pub success_count: u32,
    #[serde(default)]
    pub drift_count: u32,
    #[serde(default = "default_true")]
    pub enabled: bool,
}

static WORKFLOW_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

fn workflows_path() -> PathBuf {
    config_path()
        .parent()
        .map(|p| p.join("workflows.json"))
        .unwrap_or_else(|| PathBuf::from("workflows.json"))
}

fn read_workflows_at(path: &Path) -> Result<Vec<WorkflowEntry>, String> {
    match fs::read_to_string(path) {
        Ok(raw) => {
            serde_json::from_str(raw.trim_start_matches('\u{feff}')).map_err(|e| e.to_string())
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Vec::new()),
        Err(e) => Err(e.to_string()),
    }
}

fn save_workflows_at(path: &Path, list: &[WorkflowEntry]) -> Result<(), String> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).map_err(|e| e.to_string())?;
    }
    let tmp = path.with_extension("json.tmp");
    fs::write(
        &tmp,
        serde_json::to_vec_pretty(list).map_err(|e| e.to_string())?,
    )
    .map_err(|e| e.to_string())?;
    fs::rename(tmp, path).map_err(|e| e.to_string())
}

/// Rejects brittle numeric coordinate pairs such as `(785, 686)` or `（95，754）` so workflow memory
/// stores only semantic steps, app/control names, and keyboard shortcuts.
pub(crate) fn contains_coordinate_pair(text: &str) -> bool {
    let chars: Vec<char> = text.chars().collect();
    let mut i = 0;
    while i < chars.len() {
        if matches!(chars[i], '(' | '（') {
            let mut j = i + 1;
            while j < chars.len() && chars[j].is_whitespace() {
                j += 1;
            }
            let d1_start = j;
            while j < chars.len() && chars[j].is_ascii_digit() {
                j += 1;
            }
            let d1_len = j - d1_start;
            while j < chars.len() && chars[j].is_whitespace() {
                j += 1;
            }
            if d1_len >= 1 && j < chars.len() && matches!(chars[j], ',' | '，') {
                j += 1;
                while j < chars.len() && chars[j].is_whitespace() {
                    j += 1;
                }
                let d2_start = j;
                while j < chars.len() && chars[j].is_ascii_digit() {
                    j += 1;
                }
                let d2_len = j - d2_start;
                while j < chars.len() && chars[j].is_whitespace() {
                    j += 1;
                }
                if d2_len >= 1 && j < chars.len() && matches!(chars[j], ')' | '）') {
                    return true;
                }
            }
        }
        i += 1;
    }
    false
}

fn dedup_trimmed(items: Vec<String>, min_chars: usize, max_items: usize, no_coords: bool) -> Vec<String> {
    let mut out = Vec::new();
    for raw in items {
        let s = raw.trim().to_string();
        if s.chars().count() < min_chars {
            continue;
        }
        if no_coords && contains_coordinate_pair(&s) {
            continue;
        }
        if !out
            .iter()
            .any(|existing: &String| existing.eq_ignore_ascii_case(&s))
        {
            out.push(s);
            if out.len() >= max_items {
                break;
            }
        }
    }
    out
}

fn clean_workflow(mut wf: WorkflowEntry) -> Result<WorkflowEntry, String> {
    wf.title = wf.title.trim().to_string();
    if wf.title.chars().count() < 2 {
        return Err("工作流标题至少 2 个字符".into());
    }
    if wf.id.trim().is_empty() {
        wf.id = format!("wf_{}", crate::lifecycle::next_id());
    } else {
        wf.id = wf.id.trim().to_string();
    }
    wf.triggers = dedup_trimmed(wf.triggers, 3, 6, false);
    wf.involved_apps = dedup_trimmed(wf.involved_apps, 2, 6, false);
    wf.steps = dedup_trimmed(wf.steps, 2, 10, false);
    wf.caveats = dedup_trimmed(wf.caveats, 3, 6, true);
    wf.expected_signals = dedup_trimmed(wf.expected_signals, 2, 6, true);
    if wf.steps.is_empty() {
        return Err("工作流至少需要 1 条步骤说明".into());
    }
    if wf.version == 0 {
        wf.version = 1;
    }
    Ok(wf)
}

fn upsert_workflow_in_list(
    list: &mut Vec<WorkflowEntry>,
    original: Option<WorkflowEntry>,
    replacement: WorkflowEntry,
) -> Result<(), String> {
    let cleaned = clean_workflow(replacement)?;
    if let Some(orig) = original {
        let Some(pos) = list.iter().position(|w| w.id == orig.id) else {
            return Err("工作流已删除，请刷新后重试".into());
        };
        if list[pos] != orig {
            return Err("工作流已变更，请刷新后重试".into());
        }
        list[pos] = cleaned;
    } else {
        if list.iter().any(|w| w.id == cleaned.id) {
            return Err("工作流 ID 已存在".into());
        }
        list.push(cleaned);
    }
    Ok(())
}

fn delete_workflow_in_list(
    list: &mut Vec<WorkflowEntry>,
    original: WorkflowEntry,
) -> Result<(), String> {
    let Some(pos) = list.iter().position(|w| w.id == original.id) else {
        return Err("工作流不存在，请刷新后重试".into());
    };
    if list[pos] != original {
        return Err("工作流已变更，请刷新后重试".into());
    }
    list.remove(pos);
    Ok(())
}

#[tauri::command]
pub fn list_workflows() -> Result<Vec<WorkflowEntry>, String> {
    let _guard = WORKFLOW_LOCK.lock().map_err(|e| e.to_string())?;
    read_workflows_at(&workflows_path())
}

#[tauri::command]
pub fn save_workflow(
    original: Option<WorkflowEntry>,
    workflow: WorkflowEntry,
) -> Result<Vec<WorkflowEntry>, String> {
    let _guard = WORKFLOW_LOCK.lock().map_err(|e| e.to_string())?;
    let path = workflows_path();
    let mut list = read_workflows_at(&path)?;
    upsert_workflow_in_list(&mut list, original, workflow)?;
    save_workflows_at(&path, &list)?;
    Ok(list)
}

#[tauri::command]
pub fn delete_workflow(original: WorkflowEntry) -> Result<Vec<WorkflowEntry>, String> {
    let _guard = WORKFLOW_LOCK.lock().map_err(|e| e.to_string())?;
    let path = workflows_path();
    let mut list = read_workflows_at(&path)?;
    delete_workflow_in_list(&mut list, original)?;
    save_workflows_at(&path, &list)?;
    Ok(list)
}

/// Deterministically matches a user task against enabled workflows.
/// Matches an explicit `【title】` reference, exact title equality, or a configured trigger phrase (>= 3 chars).
/// Abstains (`None`) if >= 2 distinct workflows match to avoid ambiguous hijacking.
pub(crate) fn match_workflow<'a>(
    workflows: &'a [WorkflowEntry],
    task: &str,
) -> Option<&'a WorkflowEntry> {
    let norm_task = task.trim().to_lowercase();
    if norm_task.is_empty() {
        return None;
    }
    let mut hits: Vec<&WorkflowEntry> = Vec::new();
    for wf in workflows {
        if !wf.enabled {
            continue;
        }
        let title_lower = wf.title.trim().to_lowercase();
        let explicit_title = !title_lower.is_empty()
            && (norm_task.contains(&format!("【{title_lower}】"))
                || norm_task.contains(&format!("[{title_lower}]"))
                || norm_task == title_lower);
        let trigger_hit = wf.triggers.iter().any(|t| {
            let tl = t.trim().to_lowercase();
            tl.chars().count() >= 3 && norm_task.contains(&tl)
        });
        if explicit_title || trigger_hit {
            hits.push(wf);
        }
    }
    if hits.len() == 1 {
        Some(hits[0])
    } else {
        if hits.len() > 1 {
            append_agent_log(&format!(
                "[workflow] ambiguous trigger abstained (matches={})",
                hits.len()
            ));
        }
        None
    }
}

/// Composes a matched workflow fast-path with caveats, expected signals, drift guidance, and
/// each involved application's healthy single-app `PlaybookEntry` (excluding quarantined playbooks).
pub(crate) fn format_workflow_prompt(
    wf: &WorkflowEntry,
    books: &HashMap<String, PlaybookEntry>,
) -> String {
    let kind_label = if wf.auto_learned {
        format!("自学习记忆工作流 v{}", wf.version.max(1))
    } else {
        "跨应用常用工作流".to_string()
    };
    let mut block = format!(
        "\n【{kind_label}（{}）—— 优先按已验证快路径执行；若当前界面已更新或连续两步不符预期，请立即放弃旧步骤并按实时画面自主探索】",
        wf.title
    );
    for (idx, step) in wf.steps.iter().enumerate() {
        block.push_str(&format!("\n{}. {}", idx + 1, step));
    }
    if !wf.caveats.is_empty() {
        block.push_str(&format!("\n⚠ 历史避坑提醒：{}", wf.caveats.join("；")));
    }
    if !wf.expected_signals.is_empty() {
        block.push_str(&format!(
            "\n✓ 预期成功标志：{}",
            wf.expected_signals.join("、")
        ));
    }
    let mut attached_keys: Vec<String> = Vec::new();
    for app in &wf.involved_apps {
        if let Some(resolved_key) = resolve_playbook_key(books, Some(app), None) {
            if attached_keys.contains(&resolved_key) {
                continue;
            }
            if let Some(entry) = books.get(&resolved_key) {
                if entry.briefing_meta.status != MemoryHealth::Quarantined {
                    let sub = format_playbook_block(&resolved_key, entry, true);
                    if !sub.is_empty() {
                        block.push_str(&sub);
                        attached_keys.push(resolved_key);
                    }
                }
            }
        }
    }
    block
}

/// Per-task runtime state for fast-path workflow execution and step-level drift detection.
#[derive(Default, Debug, Clone)]
pub(crate) struct WorkflowRuntime {
    matched: Option<WorkflowEntry>,
    drifted: bool,
    drift_reason: Option<String>,
    drift_notified: bool,
}

impl WorkflowRuntime {
    pub(crate) fn for_task(task: &str) -> (Self, Option<String>) {
        let Ok(list) = list_workflows() else {
            return (Self::default(), None);
        };
        let Some(wf) = match_workflow(&list, task).cloned() else {
            return (Self::default(), None);
        };
        let books = list_playbooks().unwrap_or_default();
        let prompt = format_workflow_prompt(&wf, &books);
        append_agent_log(&format!(
            "  -> matched workflow [{}] (v{}, auto={}, steps={}, caveats={}, apps={})",
            wf.title,
            wf.version.max(1),
            wf.auto_learned,
            wf.steps.len(),
            wf.caveats.len(),
            wf.involved_apps.len()
        ));
        (
            Self {
                matched: Some(wf),
                drifted: false,
                drift_reason: None,
                drift_notified: false,
            },
            Some(prompt),
        )
    }

    #[cfg(test)]
    pub(crate) fn from_matched(wf: WorkflowEntry) -> Self {
        Self {
            matched: Some(wf),
            drifted: false,
            drift_reason: None,
            drift_notified: false,
        }
    }

    /// Marks the active workflow as drifted (e.g. UI update changed layout, open_app missed,
    /// ClickGuard blocked, done rejected, or user steered away) and emits a one-time tactical
    /// instruction releasing the model from the stale fast-path into autonomous exploration.
    pub(crate) fn record_drift(&mut self, reason: &str) -> Option<String> {
        let wf = self.matched.as_ref()?;
        self.drifted = true;
        if self.drift_reason.is_none() {
            self.drift_reason = Some(reason.to_string());
        }
        if self.drift_notified {
            return None;
        }
        self.drift_notified = true;
        append_agent_log(&format!(
            "[workflow] drift detected on [{}]: {reason} -> switching to autonomous exploration",
            wf.title
        ));
        Some(format!(
            "\n🔄【工作流偏差自愈】原记忆工作流「{}」在当前画面出现偏差（{reason}），可能是软件已更新或前置状态不同。请立即放弃旧工作流束缚，完全依据当前实时画面与 OCR 自主摸索完成任务！完成后系统将自动重炼并更新记忆。",
            wf.title
        ))
    }

    pub(crate) fn matched_workflow(&self) -> Option<&WorkflowEntry> {
        self.matched.as_ref()
    }

    pub(crate) fn is_drifted(&self) -> bool {
        self.drifted
    }

    pub(crate) fn drift_reason(&self) -> Option<&str> {
        self.drift_reason.as_deref()
    }
}

/// Lean, privacy-safe, coordinate-free structured trajectory record fed to the background curator.
#[derive(Debug, Clone)]
pub(crate) struct TrajectoryEvent {
    pub step: usize,
    pub window_title: String,
    pub action: String,
    pub outcome: String,
    pub note: Option<String>,
}

#[derive(Default, Debug, Clone)]
pub(crate) struct TrajectoryRecorder {
    events: Vec<TrajectoryEvent>,
}

impl TrajectoryRecorder {
    pub(crate) fn new() -> Self {
        Self::default()
    }

    pub(crate) fn push(
        &mut self,
        step: usize,
        window_title: &str,
        action: impl Into<String>,
        outcome: impl Into<String>,
        note: Option<String>,
    ) {
        if self.events.len() >= 48 {
            self.events.remove(0);
        }
        self.events.push(TrajectoryEvent {
            step,
            window_title: window_title.chars().take(48).collect(),
            action: action.into().chars().take(80).collect(),
            outcome: outcome.into().chars().take(80).collect(),
            note: note.map(|s| s.chars().take(100).collect()),
        });
    }

    pub(crate) fn is_empty(&self) -> bool {
        self.events.is_empty()
    }

    pub(crate) fn format_for_curator(&self) -> String {
        self.events
            .iter()
            .map(|e| {
                let mut line = format!(
                    "S{} [win={}] {} => {}",
                    e.step, e.window_title, e.action, e.outcome
                );
                if let Some(ref n) = e.note {
                    if !n.trim().is_empty() {
                        line.push_str(&format!(" ({n})"));
                    }
                }
                line
            })
            .collect::<Vec<_>>()
            .join("\n")
    }
}

#[derive(Debug, Clone, Deserialize, Default)]
#[serde(rename_all = "camelCase")]
pub(crate) struct CuratedWorkflowDraft {
    #[serde(default)]
    pub worth_saving: bool,
    #[serde(default)]
    pub title: String,
    #[serde(default)]
    pub triggers: Vec<String>,
    #[serde(default)]
    pub involved_apps: Vec<String>,
    #[serde(default)]
    pub steps: Vec<String>,
    #[serde(default)]
    pub caveats: Vec<String>,
    #[serde(default)]
    pub expected_signals: Vec<String>,
}

pub(crate) fn parse_curated_workflow(raw: &str) -> Option<CuratedWorkflowDraft> {
    let val = parse_review(raw)?;
    serde_json::from_value(val).ok()
}

fn merge_unique(base: &mut Vec<String>, incoming: Vec<String>, max_items: usize) {
    for item in incoming {
        if !base.iter().any(|e| e.eq_ignore_ascii_case(&item)) {
            base.push(item);
            if base.len() >= max_items {
                break;
            }
        }
    }
}

/// Applies the background curator's distilled draft to `list` deterministically:
/// - On `succeeded == true`: prunes brittle coordinate steps, updates/re-distills an existing workflow
///   (archiving old `steps` to `previous_steps` when drifted or changed), or creates a new auto-learned
///   workflow if `worth_saving == true`.
/// - On `succeeded == false`: NEVER creates or overwrites verified `steps` (anti-poisoning guarantee!);
///   only appends deduplicated failure `caveats` to a matched workflow so the next run avoids the pitfall.
pub(crate) fn apply_curated_workflow_update(
    list: &mut Vec<WorkflowEntry>,
    matched_id: Option<&str>,
    drifted: bool,
    succeeded: bool,
    draft: CuratedWorkflowDraft,
    now_secs: u64,
) -> Option<String> {
    let clean_steps = dedup_trimmed(draft.steps, 3, 8, true);
    let clean_caveats = dedup_trimmed(draft.caveats, 3, 5, true);
    let clean_triggers = dedup_trimmed(draft.triggers, 3, 5, false);
    let clean_apps = dedup_trimmed(draft.involved_apps, 2, 5, false);
    let clean_signals = dedup_trimmed(draft.expected_signals, 2, 5, true);
    let clean_title = draft.title.trim().to_string();

    let existing_pos = matched_id
        .and_then(|id| list.iter().position(|w| w.id == id))
        .or_else(|| {
            (!clean_title.is_empty())
                .then(|| {
                    list.iter()
                        .position(|w| w.title.trim().eq_ignore_ascii_case(&clean_title))
                })
                .flatten()
        });

    if !succeeded {
        // Failure reflection: anti-poisoning — NEVER create or overwrite verified steps.
        let pos = existing_pos?;
        if clean_caveats.is_empty() && !drifted {
            return None;
        }
        let wf = &mut list[pos];
        merge_unique(&mut wf.caveats, clean_caveats, 6);
        if drifted {
            wf.drift_count = wf.drift_count.saturating_add(1);
        }
        wf.updated_at = now_secs;
        return Some(format!(
            "failure_caveats_updated id={} title='{}' caveats={}",
            wf.id,
            wf.title,
            wf.caveats.len()
        ));
    }

    if let Some(pos) = existing_pos {
        let wf = &mut list[pos];
        let steps_changed = !clean_steps.is_empty() && clean_steps != wf.steps;
        if (drifted || steps_changed) && !clean_steps.is_empty() {
            if !wf.steps.is_empty() && wf.steps != clean_steps {
                wf.previous_steps = wf.steps.clone();
            }
            wf.steps = clean_steps;
            wf.version = wf.version.max(1).saturating_add(1);
        }
        merge_unique(&mut wf.caveats, clean_caveats, 6);
        merge_unique(&mut wf.triggers, clean_triggers, 6);
        merge_unique(&mut wf.involved_apps, clean_apps, 6);
        if !clean_signals.is_empty() {
            wf.expected_signals = clean_signals;
        }
        wf.success_count = wf.success_count.saturating_add(1);
        if drifted {
            wf.drift_count = wf.drift_count.saturating_add(1);
        }
        wf.updated_at = now_secs;
        return Some(format!(
            "updated id={} title='{}' v={} drifted={} steps={} caveats={}",
            wf.id,
            wf.title,
            wf.version.max(1),
            drifted,
            wf.steps.len(),
            wf.caveats.len()
        ));
    }

    if !draft.worth_saving || clean_title.chars().count() < 2 || clean_steps.is_empty() {
        return None;
    }
    let auto_count = list.iter().filter(|w| w.auto_learned).count();
    if auto_count >= 40 {
        return None;
    }
    let mut triggers = clean_triggers;
    if triggers.is_empty() && clean_title.chars().count() >= 3 {
        triggers.push(clean_title.clone());
    }
    let id = format!("wf_auto_{}", crate::lifecycle::next_id());
    let entry = WorkflowEntry {
        id: id.clone(),
        title: clean_title.clone(),
        triggers,
        involved_apps: clean_apps,
        steps: clean_steps,
        caveats: clean_caveats,
        expected_signals: clean_signals,
        version: 1,
        previous_steps: Vec::new(),
        auto_learned: true,
        updated_at: now_secs,
        success_count: 1,
        drift_count: 0,
        enabled: true,
    };
    list.push(entry);
    Some(format!("created id={id} title='{clean_title}' v=1"))
}

/// Asynchronous Background Trajectory Curator (0ms foreground latency):
/// Runs after task completion (or non-cancelled failure) to distill clean reusable workflows,
/// re-distill drifted workflows after UI updates, or extract failure caveats into `workflows.json`.
#[allow(clippy::too_many_arguments)]
pub(crate) fn spawn_curate_workflow_from_trajectory(
    cfg: AppConfig,
    task: String,
    succeeded: bool,
    effective_steps: usize,
    workflow_rt: WorkflowRuntime,
    steering_notes: Vec<String>,
    trajectory: TrajectoryRecorder,
    final_summary: String,
) {
    if trajectory.is_empty() {
        return;
    }
    // Skip trivial 1-step launches unless an existing workflow was active or drifted.
    if effective_steps < 2 && workflow_rt.matched_workflow().is_none() {
        return;
    }
    // For failures with no matched workflow, there is no workflow slot to attach caveats to.
    if !succeeded && workflow_rt.matched_workflow().is_none() {
        return;
    }

    tokio::spawn(async move {
        let ep = {
            let dp = cfg.resolve_role("deep_planner");
            if dp.has_credentials() && !dp.api_base.is_empty() {
                dp
            } else {
                cfg.resolve_role("fast_eye")
            }
        };
        if !ep.has_credentials() || ep.api_base.is_empty() {
            return;
        }
        let model = if ep.model.is_empty() {
            "qwen4-max".to_string()
        } else {
            ep.model.clone()
        };
        let url = format!("{}/chat/completions", ep.api_base);
        let Ok(client) = reqwest::Client::builder()
            .timeout(Duration::from_secs(16))
            .build()
        else {
            return;
        };

        let trace_txt = trajectory.format_for_curator();
        let steer_txt = if steering_notes.is_empty() {
            "无".to_string()
        } else {
            steering_notes.join("；")
        };
        let existing_ctx = match workflow_rt.matched_workflow() {
            Some(wf) => format!(
                "\n已有匹配工作流：id={} title='{}' v={} drifted={} drift_reason={:?}\n旧步骤：{:?}\n旧避坑：{:?}",
                wf.id,
                wf.title,
                wf.version.max(1),
                workflow_rt.is_drifted(),
                workflow_rt.drift_reason(),
                wf.steps,
                wf.caveats
            ),
            None => "\n已有匹配工作流：无（首次自主探索任务）".to_string(),
        };

        let sys = if succeeded {
            "你是桌面 Agent 的【后台日志反思与工作流记忆提炼器】。请阅读本次已核实成功的执行轨迹，剔除所有点偏、重复、绕路和无效试探，提炼一份下次可直接加速执行的极简语义工作流 JSON。\n\
硬规则：\n\
1. 严禁写入任何屏幕数字坐标对如 (785,686)，只写应用全名、快捷键、按钮/菜单文字与可见状态！\n\
2. 若存在已有工作流且发生漂移（drifted=true）或有更短路径，用本次新跑通的最短步骤更新 steps。\n\
3. 把本次绕路/miss/用户纠偏提炼为 1~3 条简短 caveats（避坑提醒，如“本机应用名为 MiniMax Code，勿调用 open_app(MiniMax)”）。\n\
4. triggers 给 2~4 条简洁中文触发短语（每条 >= 3 字，能自然匹配用户同类指令，勿太泛导致误触发）。\n\
仅输出严格 JSON（不要 Markdown 代码块）：\n\
{\"worthSaving\":true,\"title\":\"简洁工作流名\",\"triggers\":[\"...\"],\"involvedApps\":[\"...\"],\"steps\":[\"步骤1\",\"步骤2\"],\"caveats\":[\"避坑1\"],\"expectedSignals\":[\"成功可见文字1\"]}"
        } else {
            "你是桌面 Agent 的【后台失败日志排错反思器】。本次按既有工作流执行未能完成，请分析失败/卡顿轨迹，仅提炼 1~2 条具体可执行的 caveats（避坑提示，绝不含屏幕坐标，不修改原有 steps），帮助下次执行避免踩同一个坑。\n\
仅输出严格 JSON（不要 Markdown 代码块）：\n\
{\"worthSaving\":false,\"title\":\"\",\"triggers\":[],\"involvedApps\":[],\"steps\":[],\"caveats\":[\"避坑1\"],\"expectedSignals\":[]}"
        };

        let user = format!(
            "用户任务：{task}\n执行结果（succeeded={succeeded}）：{final_summary}\n用户中途纠偏：{steer_txt}{existing_ctx}\n结构化轨迹日志：\n{trace_txt}"
        );

        let mut payload = serde_json::json!({
            "model": model,
            "temperature": 0.0,
            "max_tokens": 520,
            "messages": [
                { "role": "system", "content": sys },
                { "role": "user", "content": user }
            ]
        });
        if ep.provider_id == "bailian" {
            payload["enable_thinking"] = serde_json::json!(false);
        }

        let mut req = client.post(&url).json(&payload);
        if !ep.api_key.is_empty() {
            req = req.bearer_auth(&ep.api_key);
        }
        let Ok(resp) = req.send().await else {
            return;
        };
        if !resp.status().is_success() {
            return;
        }
        let Ok(body) = resp.json::<serde_json::Value>().await else {
            return;
        };
        let (in_tok, out_tok) = extract_http_usage(&body);
        record_llm_usage(None, &ep.provider_id, &model, in_tok, out_tok);
        let Some(raw) = body
            .pointer("/choices/0/message/content")
            .and_then(|v| v.as_str())
        else {
            return;
        };
        let Some(draft) = parse_curated_workflow(raw) else {
            append_agent_log("[curator] skipped: invalid JSON draft");
            return;
        };

        let matched_id = workflow_rt.matched_workflow().map(|w| w.id.as_str());
        let drifted = workflow_rt.is_drifted();
        let Ok(_guard) = WORKFLOW_LOCK.lock() else {
            return;
        };
        let path = workflows_path();
        let Ok(mut list) = read_workflows_at(&path) else {
            return;
        };
        if let Some(summary) = apply_curated_workflow_update(
            &mut list,
            matched_id,
            drifted,
            succeeded,
            draft,
            now_unix_secs(),
        ) {
            if let Err(e) = save_workflows_at(&path, &list) {
                append_agent_log(&format!("[curator] save workflows.json failed: {e}"));
            } else {
                append_agent_log(&format!("[curator] workflow memory {summary}"));
            }
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn workflow_matching_composition_and_cas_persistence() {
        let dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("target")
            .join("tmp-r23-tests")
            .join(format!(
                "wf-{}-{}",
                std::process::id(),
                crate::lifecycle::next_id()
            ));
        let path = dir.join("workflows.json");

        let wf1 = WorkflowEntry {
            id: "wf_daily".into(),
            title: "每日仓库动态汇总".into(),
            triggers: vec!["汇总今天仓库动态".into(), "每日动态".into()],
            involved_apps: vec!["WeChat".into(), "已隔离应用".into()],
            steps: vec![
                "在浏览器打开仓库 Issues 页查看今日新增条目".into(),
                "切换到记事本整理要点并保存".into(),
            ],
            enabled: true,
            ..Default::default()
        };
        let wf2 = WorkflowEntry {
            id: "wf_disabled".into(),
            title: "已停用流程".into(),
            triggers: vec!["汇总今天仓库动态".into()],
            involved_apps: vec![],
            steps: vec!["不应被触发".into()],
            enabled: false,
            ..Default::default()
        };

        let mut list = Vec::new();
        upsert_workflow_in_list(&mut list, None, wf1.clone()).unwrap();
        upsert_workflow_in_list(&mut list, None, wf2.clone()).unwrap();
        save_workflows_at(&path, &list).unwrap();

        let reloaded = read_workflows_at(&path).unwrap();
        assert_eq!(reloaded.len(), 2);

        // Enabled workflow matches trigger; disabled workflow does not cause ambiguity
        let matched = match_workflow(&reloaded, "帮我汇总今天仓库动态").unwrap();
        assert_eq!(matched.id, "wf_daily");
        // Explicit title match works too
        assert_eq!(
            match_workflow(&reloaded, "按【每日仓库动态汇总】执行")
                .map(|w| w.id.as_str()),
            Some("wf_daily")
        );

        // Composes with healthy single-app playbook via alias ("WeChat" -> "微信") while skipping quarantined app
        let mut books = HashMap::new();
        books.insert(
            "微信".into(),
            PlaybookEntry {
                app_key: "微信".into(),
                aliases: vec!["WeChat".into()],
                briefing: "Ctrl+F 查找联系人".into(),
                ..Default::default()
            },
        );
        let mut bad = PlaybookEntry {
            app_key: "已隔离应用".into(),
            briefing: "过期旧步骤".into(),
            ..Default::default()
        };
        bad.briefing_meta.status = MemoryHealth::Quarantined;
        books.insert("已隔离应用".into(), bad);

        let prompt = format_workflow_prompt(matched, &books);
        assert!(prompt.contains("每日仓库动态汇总"));
        assert!(prompt.contains("Ctrl+F 查找联系人"));
        assert!(!prompt.contains("过期旧步骤"));

        // CAS protects concurrent edits and deletion
        let saved_wf1 = reloaded[0].clone();
        let mut edited = saved_wf1.clone();
        edited.title = "每日仓库动态汇总 v2".into();
        let mut list2 = reloaded;
        upsert_workflow_in_list(&mut list2, Some(saved_wf1.clone()), edited.clone()).unwrap();
        assert!(upsert_workflow_in_list(&mut list2, Some(saved_wf1), edited.clone()).is_err());
        delete_workflow_in_list(&mut list2, edited).unwrap();
        assert_eq!(list2.len(), 1);

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn curator_auto_distills_strips_coords_handles_drift_and_prevents_failure_poisoning() {
        // 1. Legacy JSON without Round 26B fields deserializes cleanly
        let legacy: Vec<WorkflowEntry> = serde_json::from_str(
            r#"[{"id":"wf_old","title":"旧流程","triggers":["旧触发词"],"involvedApps":[],"steps":["打开应用"],"enabled":true}]"#,
        )
        .unwrap();
        assert_eq!(legacy[0].version, 0);
        assert!(legacy[0].caveats.is_empty());

        // 2. First-time successful exploration auto-creates workflow and strips brittle coordinates
        let mut list = Vec::new();
        let raw_draft = r#"```json
        {
          "worthSaving": true,
          "title": "查看桌面端用量",
          "triggers": ["查看桌面端用量", "桌面端用量"],
          "involvedApps": ["DemoCode"],
          "steps": [
            "使用 open_app(\"DemoCode\") 打开桌面端",
            "点击左下角用户头像 (46, 921)",
            "点击左下角用户头像展开菜单",
            "点击菜单中的「用量」进入用量详情页"
          ],
          "caveats": ["本机实际应用名为 DemoCode，不要调用 open_app(\"Demo\")"],
          "expectedSignals": ["用量与模型", "5小时限额"]
        }
        ```"#;
        let draft = parse_curated_workflow(raw_draft).unwrap();
        let summary =
            apply_curated_workflow_update(&mut list, None, false, true, draft, 1000).unwrap();
        assert!(summary.contains("created"));
        assert_eq!(list.len(), 1);
        assert!(list[0].auto_learned);
        assert_eq!(list[0].version, 1);
        // Coordinate-containing step must have been stripped
        assert_eq!(list[0].steps.len(), 3);
        assert!(!list[0].steps.iter().any(|s| s.contains("921")));
        let wf_id = list[0].id.clone();

        // 3. Runtime drift detection fires one-time self-healing instruction
        let mut rt = WorkflowRuntime::from_matched(list[0].clone());
        assert!(!rt.is_drifted());
        let notice = rt.record_drift("画面连续 2 步无变化");
        assert!(notice.is_some() && notice.unwrap().contains("工作流偏差自愈"));
        assert!(rt.is_drifted());
        // Second drift call in same task does not spam repeated banner
        assert!(rt.record_drift("again").is_none());

        // 4. Failure reflection NEVER poisons verified steps, only appends caveats
        let fail_draft = CuratedWorkflowDraft {
            worth_saving: true,
            title: "查看桌面端用量".into(),
            steps: vec!["错误未验证步骤".into()],
            caveats: vec!["新版菜单已移至右上角设置图标".into()],
            ..Default::default()
        };
        let fail_res = apply_curated_workflow_update(
            &mut list,
            Some(&wf_id),
            true,
            false,
            fail_draft,
            2000,
        );
        assert!(fail_res.unwrap().contains("failure_caveats_updated"));
        assert_eq!(list[0].steps.len(), 3);
        assert!(!list[0].steps.iter().any(|s| s.contains("错误未验证")));
        assert_eq!(list[0].caveats.len(), 2);
        assert_eq!(list[0].drift_count, 1);

        // 5. After re-exploring and succeeding, curator re-distills steps, preserves previous_steps, bumps version
        let healed_draft = CuratedWorkflowDraft {
            worth_saving: true,
            title: "查看桌面端用量".into(),
            steps: vec![
                "使用 open_app(\"DemoCode\") 打开桌面端".into(),
                "点击右上角设置图标进入用量页".into(),
            ],
            caveats: vec!["新版菜单已移至右上角设置图标".into()],
            expected_signals: vec!["用量与模型".into()],
            ..Default::default()
        };
        let heal_res = apply_curated_workflow_update(
            &mut list,
            Some(&wf_id),
            true,
            true,
            healed_draft,
            3000,
        );
        assert!(heal_res.unwrap().contains("v=2"));
        assert_eq!(list[0].version, 2);
        assert_eq!(list[0].previous_steps.len(), 3);
        assert_eq!(list[0].steps.len(), 2);
        assert_eq!(list[0].success_count, 2);
        assert_eq!(list[0].drift_count, 2);
    }
}
