use chrono::Local;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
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
const DREAM_TIMEOUT_SECS: u64 = 15;
const DREAM_MAX_TOKENS: u32 = 1000;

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
    let privacy_shield: Arc<AtomicBool> = agent.privacy_shield_flag();
    let gen_before = agent.current_stop_generation();
    let priv_epoch_before = agent.privacy_shield_epoch();
    let dir = storage::data_dir()?;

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

    let traces_txt = serde_json::to_string(&eligible_traces).unwrap_or_else(|_| "[]".to_string());
    let user_text = format!(
        "{}\n\n【近期脱敏任务证据（最多 6 条）】\n{}",
        memory_block, traces_txt
    );

    let outcome = planner::execute_text_role_call::<MemoryPatchProposal>(
        cfg,
        system_prompt,
        &user_text,
        DREAM_MAX_TOKENS,
        DREAM_TIMEOUT_SECS,
        Some(&privacy_shield),
    )
    .await;

    let Some(out) = outcome else {
        return Ok(OrganizeResult {
            ok: false,
            changes: 0,
            message: "规划模型暂时不可用，稍后再试".to_string(),
        });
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
            message: "本次整理未返回有效变更".to_string(),
        });
    };

    // P1-02: preserve actual oldest evidence trace timestamp instead of `now_ms()` so
    // anti-resurrection watermarks accurately fence out old traces!
    let evidence_ts = eligible_traces
        .iter()
        .map(|t| t.finished_at)
        .min()
        .unwrap_or(0);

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

    // Update Dreaming bookkeeping & ONLY clear dirty apps unchanged since snapshot (P1-07)
    {
        let _g = io_lock().lock().unwrap();
        if let Ok(mut st) = load_memory_state_in(&dir) {
            st.last_dream_at = now_ms();
            for k in &focused_apps {
                if let Some(snap_ts) = dirty_ts_snapshot.get(k) {
                    let unchanged = st
                        .dirty_apps
                        .get(k)
                        .map(|m| m.updated_at <= *snap_ts)
                        .unwrap_or(false);
                    if unchanged {
                        st.dirty_apps.remove(k);
                    }
                }
            }
            for tr in &eligible_traces {
                st.mark_trace_consumed(&tr.task_id);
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

fn collect_eligible_traces_for_dreaming(
    traces_dir: &PathBuf,
    st: &MemoryState,
    focused_apps: &[String],
) -> Vec<crate::memory::learning_trace::LearningTrace> {
    let Ok(entries) = std::fs::read_dir(traces_dir) else {
        return Vec::new();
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

    let mut out = Vec::new();
    for (_, path) in dirs.into_iter().take(24) {
        let Some(tr) = load_sanitized_trace_from_dir(&path) else {
            continue;
        };
        // P1-02: skip already-consumed traces (including traces whose derived experience was deleted)
        if st.consumed_trace_ids.iter().any(|c| c == &tr.task_id) {
            continue;
        }
        if st.is_trace_forgotten(None, tr.finished_at) {
            continue;
        }
        let app_hit = focused_apps.is_empty()
            || tr.involved_apps.iter().any(|a| {
                focused_apps
                    .iter()
                    .any(|f| f.eq_ignore_ascii_case(a))
            });
        if !app_hit {
            continue;
        }
        if tr.involved_apps.iter().any(|a| st.is_trace_forgotten(Some(a), tr.finished_at)) {
            continue;
        }
        out.push(tr);
        if out.len() >= 6 {
            break;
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
}
