use std::collections::HashSet;

use crate::memory::{
    is_generic_host_exe, ExperienceItem, ExperienceStatus, PlaybookEntry, PlaybookMap,
    UserPreference, WorkflowEntry,
};

/// Hard character budget for Tier-1 visual controller active injection (DESIGN.md §6.3).
pub const CONTROLLER_INJECTION_MAX_CHARS: usize = 600;

/// Character budget for Tier-2 Planner role-scoped recall (DESIGN.md §6.3).
pub const PLANNER_RECALL_MAX_CHARS: usize = 3200;

/// 60 days in milliseconds for stale unverified warning.
pub const STALE_UNVERIFIED_MS: i64 = 60 * 24 * 3600 * 1000;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InjectedMemoryRef {
    pub memory_id: String,
    pub scope: String, // "preference" | "experience" | "workflow"
    pub app_key: String,
    pub summary: String,
}

#[derive(Debug, Clone, Default)]
pub struct RecalledMemoryBundle {
    pub prompt_block: String,
    pub injected_refs: Vec<InjectedMemoryRef>,
    pub matched_app_keys: Vec<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PlannerRecallMode {
    Planning,
    StagnationRescue,
}

fn contains_ci(haystack: &str, needle: &str) -> bool {
    let n = needle.trim();
    if n.chars().count() < 2 {
        return false;
    }
    haystack.to_lowercase().contains(&n.to_lowercase())
}

fn score_playbook_match(
    entry: &PlaybookEntry,
    goal: &str,
    fg_exe: &str,
    fg_title: &str,
) -> u32 {
    let mut score: u32 = 0;

    // 1. Non-host exclusive executable match (strongest signal)
    let exe_trimmed = fg_exe.trim();
    if !exe_trimmed.is_empty() && !is_generic_host_exe(exe_trimmed) {
        if entry
            .exe_names
            .iter()
            .any(|e| e.eq_ignore_ascii_case(exe_trimmed))
        {
            score += 100;
        }
    }

    // 2. App key or alias appears in user goal
    if contains_ci(goal, &entry.app_key) {
        score += 60;
    }
    for alias in &entry.aliases {
        if contains_ci(goal, alias) {
            score += 55;
            break;
        }
    }

    // 3. Foreground window title relevance:
    //    P2-02: for generic hosts (browsers/explorer/terminal), take the MAX of app_key/alias title
    //    points (capped at 25, strictly below Tier-1 threshold 40) so app_key + alias cannot stack to 45!
    let generic_host = exe_trimmed.is_empty() || is_generic_host_exe(exe_trimmed);
    let (title_key_pts, title_alias_pts) = if generic_host { (25, 20) } else { (40, 35) };
    if !fg_title.trim().is_empty() {
        let mut title_score: u32 = 0;
        if entry.app_key.chars().count() >= 3 && contains_ci(fg_title, &entry.app_key) {
            title_score = title_score.max(title_key_pts);
        }
        for alias in &entry.aliases {
            if alias.chars().count() >= 3 && contains_ci(fg_title, alias) {
                title_score = title_score.max(title_alias_pts);
                break;
            }
        }
        score += title_score;
    }

    score
}

fn score_workflow_match(wf: &WorkflowEntry, goal: &str, matched_apps: &[String]) -> u32 {
    if !wf.enabled {
        return 0;
    }
    let mut score: u32 = 0;
    if contains_ci(goal, &wf.title) {
        score += 70;
    }
    for trig in &wf.triggers {
        if trig.trim().chars().count() >= 3 && contains_ci(goal, trig) {
            score += 80;
            break;
        }
    }
    for app in &wf.involved_apps {
        if contains_ci(goal, app) || matched_apps.iter().any(|m| m.eq_ignore_ascii_case(app)) {
            score += 20;
        }
    }
    score
}

fn truncate_chars(s: &str, max_chars: usize) -> String {
    if s.chars().count() <= max_chars {
        return s.to_string();
    }
    let mut out: String = s.chars().take(max_chars.saturating_sub(1)).collect();
    out.push('…');
    out
}

fn format_exp_line(exp: &ExperienceItem, now_ms: i64, include_status_hint: bool) -> String {
    let mut line = exp.content.trim().to_string();
    if !exp.precondition.trim().is_empty() {
        line.push_str(&format!("（前提：{}）", exp.precondition.trim()));
    }
    if include_status_hint {
        if exp.status == ExperienceStatus::Candidate {
            line.push_str(" [未验证候选]");
        } else if exp.status == ExperienceStatus::Demoted {
            line.push_str(" [近期曾失效，请谨慎核对]");
        }
    }
    if exp.last_verified_at > 0
        && now_ms.saturating_sub(exp.last_verified_at) > STALE_UNVERIFIED_MS
        && !exp.user_locked
    {
        line.push_str(" [久未验证]");
    }
    line
}

/// Tier 1: Deterministic lightweight active injection for the real-time visual controller.
/// Strictly enforces `<= CONTROLLER_INJECTION_MAX_CHARS` (600 chars), Top 1~2 verified/stable
/// entries, excludes `Candidate`/`Quarantined`/session-bypassed IDs, and explicitly marks soft-reference priority.
pub fn recall_for_controller(
    books: &PlaybookMap,
    workflows: &[WorkflowEntry],
    preferences: &[UserPreference],
    goal: &str,
    fg_exe: &str,
    fg_title: &str,
    bypassed_ids: &HashSet<String>,
    now_ms: i64,
) -> RecalledMemoryBundle {
    let mut bundle = RecalledMemoryBundle::default();

    // 1. Active verified/stable user preferences (max 3 concise lines; Quarantined ALWAYS blocked)
    let active_prefs: Vec<&UserPreference> = preferences
        .iter()
        .filter(|p| {
            !bypassed_ids.contains(&p.id)
                && p.status != ExperienceStatus::Quarantined
                && (p.user_locked || p.status.is_injectable_for_controller())
                && !p.content.trim().is_empty()
        })
        .take(3)
        .collect();

    // 2. Top 1~2 matched playbooks
    let mut scored_books: Vec<(u32, &PlaybookEntry)> = books
        .values()
        .filter(|b| !bypassed_ids.contains(&b.id))
        .map(|b| (score_playbook_match(b, goal, fg_exe, fg_title), b))
        .filter(|(s, _)| *s >= 40)
        .collect();
    scored_books.sort_by(|a, b| b.0.cmp(&a.0));
    scored_books.truncate(2);

    let matched_app_keys: Vec<String> = scored_books
        .iter()
        .map(|(_, b)| b.app_key.clone())
        .collect();
    bundle.matched_app_keys = matched_app_keys.clone();

    // 3. Top 1 matched workflow (only if clearly matched by trigger/title)
    let mut scored_wfs: Vec<(u32, &WorkflowEntry)> = workflows
        .iter()
        .filter(|w| !bypassed_ids.contains(&w.id))
        .map(|w| (score_workflow_match(w, goal, &matched_app_keys), w))
        .filter(|(s, _)| *s >= 70)
        .collect();
    scored_wfs.sort_by(|a, b| b.0.cmp(&a.0));
    scored_wfs.truncate(1);

    if active_prefs.is_empty() && scored_books.is_empty() && scored_wfs.is_empty() {
        return bundle;
    }

    let header = "【历史偏好与经验参考（软参考：安全边界、当前指令与实时画面永远优先）】\n";
    let mut buf = String::from(header);

    // Add user preferences first (concise)
    if !active_prefs.is_empty() {
        let mut pref_lines = String::from("用户偏好：\n");
        for p in active_prefs {
            let line = format!("- {}\n", truncate_chars(p.content.trim(), 60));
            if buf.chars().count() + pref_lines.chars().count() + line.chars().count()
                > CONTROLLER_INJECTION_MAX_CHARS
            {
                break;
            }
            pref_lines.push_str(&line);
            bundle.injected_refs.push(InjectedMemoryRef {
                memory_id: p.id.clone(),
                scope: "preference".to_string(),
                app_key: String::new(),
                summary: truncate_chars(p.content.trim(), 40),
            });
        }
        if pref_lines.len() > "用户偏好：\n".len() {
            buf.push_str(&pref_lines);
        }
    }

    // Add Top 1~2 app playbooks (only Verified/Stable experiences)
    for (_, pb) in &scored_books {
        // P1-06: Quarantined ALWAYS takes priority over user_locked
        let mut usable: Vec<&ExperienceItem> = pb
            .experiences
            .iter()
            .filter(|e| {
                !bypassed_ids.contains(&e.id)
                    && e.status != ExperienceStatus::Quarantined
                    && (e.user_locked || e.status.is_injectable_for_controller())
                    && !e.content.trim().is_empty()
            })
            .collect();
        usable.sort_by(|a, b| {
            b.user_locked
                .cmp(&a.user_locked)
                .then_with(|| b.success_count.cmp(&a.success_count))
                .then_with(|| b.last_verified_at.cmp(&a.last_verified_at))
        });

        let mut section = format!("应用「{}」：\n", pb.app_key);
        let mut added_any = false;
        if usable.is_empty() && !pb.briefing.trim().is_empty() {
            let status_ok = pb
                .briefing_meta
                .as_ref()
                .map(|m| m.status != "quarantined" && m.status != "demoted")
                .unwrap_or(true);
            if status_ok {
                let line = format!("- {}\n", truncate_chars(pb.briefing.trim(), 90));
                if buf.chars().count() + section.chars().count() + line.chars().count()
                    <= CONTROLLER_INJECTION_MAX_CHARS
                {
                    section.push_str(&line);
                    added_any = true;
                    bundle.injected_refs.push(InjectedMemoryRef {
                        memory_id: pb.id.clone(),
                        scope: "playbook".to_string(),
                        app_key: pb.app_key.clone(),
                        summary: truncate_chars(pb.briefing.trim(), 40),
                    });
                }
            }
        } else {
            for exp in usable.into_iter().take(3) {
                let text = format_exp_line(exp, now_ms, false);
                let line = format!("- {}\n", truncate_chars(&text, 90));
                if buf.chars().count() + section.chars().count() + line.chars().count()
                    > CONTROLLER_INJECTION_MAX_CHARS
                {
                    break;
                }
                section.push_str(&line);
                added_any = true;
                bundle.injected_refs.push(InjectedMemoryRef {
                    memory_id: exp.id.clone(),
                    scope: "experience".to_string(),
                    app_key: pb.app_key.clone(),
                    summary: truncate_chars(&exp.content, 40),
                });
            }
        }
        if added_any {
            buf.push_str(&section);
        }
    }

    // Add Top 1 matched workflow if budget remains
    for (_, wf) in &scored_wfs {
        let steps_preview = wf
            .steps
            .iter()
            .take(4)
            .map(|s| truncate_chars(s.trim(), 36))
            .collect::<Vec<_>>()
            .join(" → ");
        if steps_preview.is_empty() {
            continue;
        }
        let line = format!("参考流程「{}」：{}\n", wf.title.trim(), steps_preview);
        if buf.chars().count() + line.chars().count() <= CONTROLLER_INJECTION_MAX_CHARS {
            buf.push_str(&line);
            bundle.injected_refs.push(InjectedMemoryRef {
                memory_id: wf.id.clone(),
                scope: "workflow".to_string(),
                app_key: wf.involved_apps.first().cloned().unwrap_or_default(),
                summary: truncate_chars(&wf.title, 40),
            });
        }
    }

    if bundle.injected_refs.is_empty() {
        return RecalledMemoryBundle::default();
    }

    bundle.prompt_block = truncate_chars(buf.trim(), CONTROLLER_INJECTION_MAX_CHARS);
    bundle
}

#[derive(Debug, Clone, Default)]
pub struct PlannerRecallResult {
    pub prompt_text: String,
    /// Candidate / Demoted experience IDs surfaced to Planner so subsequent verified execution
    /// can naturally promote/recover them (P1-06).
    pub surfaced_refs: Vec<InjectedMemoryRef>,
}

/// Tier 2: Role-scoped deeper recall for Planner (`Planning` vs `StagnationRescue`).
/// Strictly bounded (`<= 3,200` chars) and NEVER used by Verifier (DESIGN.md §6.3).
pub fn recall_for_planner(
    books: &PlaybookMap,
    workflows: &[WorkflowEntry],
    preferences: &[UserPreference],
    goal: &str,
    fg_exe: &str,
    fg_title: &str,
    bypassed_ids: &HashSet<String>,
    mode: PlannerRecallMode,
    now_ms: i64,
) -> PlannerRecallResult {
    let mut scored_books: Vec<(u32, &PlaybookEntry)> = books
        .values()
        .map(|b| (score_playbook_match(b, goal, fg_exe, fg_title), b))
        .filter(|(s, _)| *s >= 35)
        .collect();
    scored_books.sort_by(|a, b| b.0.cmp(&a.0));
    scored_books.truncate(3);

    let matched_apps: Vec<String> = scored_books.iter().map(|(_, b)| b.app_key.clone()).collect();
    let mut scored_wfs: Vec<(u32, &WorkflowEntry)> = workflows
        .iter()
        .map(|w| (score_workflow_match(w, goal, &matched_apps), w))
        .filter(|(s, _)| *s >= 40)
        .collect();
    scored_wfs.sort_by(|a, b| b.0.cmp(&a.0));
    scored_wfs.truncate(2);

    let active_prefs: Vec<&UserPreference> = preferences
        .iter()
        .filter(|p| p.status != ExperienceStatus::Quarantined && !p.content.trim().is_empty())
        .take(6)
        .collect();

    if scored_books.is_empty() && scored_wfs.is_empty() && active_prefs.is_empty() {
        return PlannerRecallResult::default();
    }

    let mut out = String::new();
    let mut surfaced_refs = Vec::new();
    if !active_prefs.is_empty() {
        out.push_str("【用户长期偏好】\n");
        for p in active_prefs {
            let tag = if p.user_locked { "" } else { " [推测候选]" };
            out.push_str(&format!("- {}{}\n", p.content.trim(), tag));
        }
    }

    for (_, pb) in scored_books {
        out.push_str(&format!("\n【应用历史经验：{}】\n", pb.app_key));
        if !pb.briefing.trim().is_empty() {
            out.push_str(&format!("简报：{}\n", pb.briefing.trim()));
        }
        for exp in &pb.experiences {
            if !exp.status.is_usable_for_planner() {
                continue;
            }
            if mode == PlannerRecallMode::Planning
                && matches!(exp.status, ExperienceStatus::Demoted)
            {
                continue;
            }
            if matches!(exp.status, ExperienceStatus::Candidate | ExperienceStatus::Demoted) {
                surfaced_refs.push(InjectedMemoryRef {
                    memory_id: exp.id.clone(),
                    scope: "experience".to_string(),
                    app_key: pb.app_key.clone(),
                    summary: truncate_chars(&exp.content, 40),
                });
            }
            let bypassed_tag = if bypassed_ids.contains(&exp.id) {
                " [本局已碰壁屏蔽，请勿重复此路]"
            } else {
                ""
            };
            let line = format_exp_line(exp, now_ms, true);
            out.push_str(&format!("- {}{}\n", line, bypassed_tag));
            if !exp.expected_signal.trim().is_empty() {
                out.push_str(&format!("  预期信号：{}\n", exp.expected_signal.trim()));
            }
        }
    }

    for (_, wf) in scored_wfs {
        out.push_str(&format!("\n【参考工作流：{}】\n", wf.title.trim()));
        for (i, step) in wf.steps.iter().enumerate() {
            out.push_str(&format!("{}. {}\n", i + 1, step.trim()));
        }
        if !wf.caveats.is_empty() {
            out.push_str(&format!("避坑：{}\n", wf.caveats.join("；")));
        }
    }

    PlannerRecallResult {
        prompt_text: truncate_chars(out.trim(), PLANNER_RECALL_MAX_CHARS),
        surfaced_refs,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::memory::{new_uuid, ExperienceSource};

    fn make_exp(content: &str, status: ExperienceStatus, locked: bool) -> ExperienceItem {
        ExperienceItem {
            id: new_uuid(),
            content: content.to_string(),
            precondition: String::new(),
            expected_signal: String::new(),
            source: if locked {
                ExperienceSource::UserExplicit
            } else {
                ExperienceSource::Distilled
            },
            status,
            user_locked: locked,
            evidence_summary: String::new(),
            evidence_task_ids: Vec::new(),
            success_count: 2,
            fail_count: 0,
            consecutive_fails: 0,
            created_at: 1000,
            updated_at: 1000,
            last_used_at: 1000,
            last_verified_at: 1000,
            previous_content: None,
            previous_precondition: None,
            auto_updated_at: None,
        }
    }

    #[test]
    fn controller_recall_enforces_600_char_cap_and_filters_candidates_and_quarantined() {
        let mut books = PlaybookMap::new();
        let cand = make_exp("未验证的猜测路径", ExperienceStatus::Candidate, false);
        let quar = make_exp("已隔离的失效路径", ExperienceStatus::Quarantined, false);
        let good = make_exp("按 Ctrl+F 聚焦搜索框", ExperienceStatus::Verified, false);
        books.insert(
            "微信".to_string(),
            PlaybookEntry {
                id: "pb-wx".to_string(),
                app_key: "微信".to_string(),
                aliases: vec!["WeChat".to_string()],
                exe_names: vec!["WeChat.exe".to_string()],
                briefing: String::new(),
                verified_routes: Vec::new(),
                user_tips: Vec::new(),
                experiences: vec![cand.clone(), quar.clone(), good.clone()],
                user_locked: false,
                updated_at: 1000,
                route_stats: None,
                briefing_meta: None,
            },
        );
        let prefs = vec![UserPreference {
            id: "pref-1".to_string(),
            content: "默认使用 Edge 浏览器".to_string(),
            source: ExperienceSource::UserExplicit,
            status: ExperienceStatus::Stable,
            user_locked: true,
            evidence_summary: String::new(),
            created_at: 1000,
            updated_at: 1000,
            last_used_at: 0,
            last_verified_at: 1000,
        }];

        let res = recall_for_controller(
            &books,
            &[],
            &prefs,
            "打开微信找文件",
            "WeChat.exe",
            "微信",
            &HashSet::new(),
            2000,
        );
        assert!(res.prompt_block.chars().count() <= CONTROLLER_INJECTION_MAX_CHARS);
        assert!(res.prompt_block.contains("Ctrl+F"));
        assert!(res.prompt_block.contains("Edge"));
        assert!(!res.prompt_block.contains("未验证的猜测路径"));
        assert!(!res.prompt_block.contains("已隔离的失效路径"));

        // Planner stagnation recall DOES surface candidate with explicit unverified label
        let planner_res = recall_for_planner(
            &books,
            &[],
            &prefs,
            "打开微信找文件",
            "WeChat.exe",
            "微信",
            &HashSet::new(),
            PlannerRecallMode::StagnationRescue,
            2000,
        );
        assert!(planner_res.prompt_text.contains("未验证的猜测路径"));
        assert!(planner_res.prompt_text.contains("未验证候选"));
        assert!(!planner_res.prompt_text.contains("已隔离的失效路径"));
        assert_eq!(planner_res.surfaced_refs.len(), 1);
    }

    #[test]
    fn generic_host_title_alone_does_not_falsely_recall_unrelated_app() {
        let mut books = PlaybookMap::new();
        let good = make_exp("Ctrl+E 导出", ExperienceStatus::Verified, false);
        books.insert(
            "Excel".to_string(),
            PlaybookEntry {
                id: "pb-xl".to_string(),
                app_key: "Excel".to_string(),
                aliases: vec!["Microsoft Excel".to_string()],
                exe_names: vec!["EXCEL.EXE".to_string()],
                briefing: String::new(),
                verified_routes: Vec::new(),
                user_tips: Vec::new(),
                experiences: vec![good],
                user_locked: false,
                updated_at: 1000,
                route_stats: None,
                briefing_meta: None,
            },
        );
        // P2-02: Chrome tab titled "Microsoft Excel 教程" (matching BOTH app_key AND alias)
        // while task is unrelated must STILL NOT inject Excel!
        let res = recall_for_controller(
            &books,
            &[],
            &[],
            "在网页里查询今天天气",
            "chrome.exe",
            "Microsoft Excel 教程 - Google Chrome",
            &HashSet::new(),
            2000,
        );
        assert!(res.prompt_block.is_empty());
    }

    #[test]
    fn bypassed_memory_ids_are_excluded_from_controller_injection() {
        let mut books = PlaybookMap::new();
        let good = make_exp("旧的导出菜单路径", ExperienceStatus::Verified, false);
        let good_id = good.id.clone();
        books.insert(
            "Excel".to_string(),
            PlaybookEntry {
                id: "pb-xl".to_string(),
                app_key: "Excel".to_string(),
                aliases: vec!["Microsoft Excel".to_string()],
                exe_names: vec!["EXCEL.EXE".to_string()],
                briefing: String::new(),
                verified_routes: Vec::new(),
                user_tips: Vec::new(),
                experiences: vec![good],
                user_locked: false,
                updated_at: 1000,
                route_stats: None,
                briefing_meta: None,
            },
        );
        let mut bypassed = HashSet::new();
        bypassed.insert(good_id);

        let res = recall_for_controller(
            &books,
            &[],
            &[],
            "在 Excel 导出 PDF",
            "EXCEL.EXE",
            "工作簿1 - Excel",
            &bypassed,
            2000,
        );
        assert!(res.prompt_block.is_empty());
    }
}
