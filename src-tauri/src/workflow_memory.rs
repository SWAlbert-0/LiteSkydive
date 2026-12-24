//! Standalone cross-application workflow memory (`%APPDATA%\LiteSkydive\workflows.json`).
//! Kept strictly separate from single-app `playbooks.json` so multi-app tasks never pollute
//! per-app playbooks. Workflows are saved explicitly by the user and composed at runtime with
//! each involved application's healthy single-app `PlaybookEntry`.
use crate::agent::append_agent_log;
use crate::config::config_path;
use crate::playbook::{
    format_playbook_block, list_playbooks, resolve_playbook_key, MemoryHealth, PlaybookEntry,
};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};

fn default_true() -> bool {
    true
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
    wf.triggers = wf
        .triggers
        .into_iter()
        .map(|s| s.trim().to_string())
        .filter(|s| s.chars().count() >= 3)
        .collect();
    wf.involved_apps = wf
        .involved_apps
        .into_iter()
        .map(|s| s.trim().to_string())
        .filter(|s| s.chars().count() >= 2)
        .collect();
    wf.steps = wf
        .steps
        .into_iter()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .collect();
    if wf.steps.is_empty() {
        return Err("工作流至少需要 1 条步骤说明".into());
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

/// Deterministically matches a user task against enabled cross-app workflows.
/// Matches an explicit `【title】` reference or a configured trigger phrase (>= 3 chars).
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

/// Composes a matched cross-app workflow skeleton with each involved application's healthy
/// single-app `PlaybookEntry`, keeping quarantined playbooks excluded.
pub(crate) fn format_workflow_prompt(
    wf: &WorkflowEntry,
    books: &HashMap<String, PlaybookEntry>,
) -> String {
    let mut block = format!(
        "\n【跨应用常用工作流（{}）—— 宏观阶段骨架，仍须以实时画面与 OCR 为准】",
        wf.title
    );
    for (idx, step) in wf.steps.iter().enumerate() {
        block.push_str(&format!("\n{}. {}", idx + 1, step));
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

pub(crate) fn build_workflow_prompt_for_task(task: &str) -> Option<(String, String)> {
    let list = list_workflows().ok()?;
    let wf = match_workflow(&list, task)?;
    let books = list_playbooks().unwrap_or_default();
    let prompt = format_workflow_prompt(wf, &books);
    append_agent_log(&format!(
        "  -> matched cross-app workflow [{}] (steps={}, apps={})",
        wf.title,
        wf.steps.len(),
        wf.involved_apps.len()
    ));
    Some((wf.title.clone(), prompt))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn workflow_matching_composition_and_cas_persistence() {
        let dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("target")
            .join("tmp-r23-tests")
            .join(format!("wf-{}-{}", std::process::id(), crate::lifecycle::next_id()));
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
        };
        let wf2 = WorkflowEntry {
            id: "wf_disabled".into(),
            title: "已停用流程".into(),
            triggers: vec!["汇总今天仓库动态".into()],
            involved_apps: vec![],
            steps: vec!["不应被触发".into()],
            enabled: false,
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
        let mut edited = wf1.clone();
        edited.title = "每日仓库动态汇总 v2".into();
        upsert_workflow_in_list(&mut list, Some(wf1.clone()), edited.clone()).unwrap();
        assert!(upsert_workflow_in_list(&mut list, Some(wf1), edited.clone()).is_err());
        delete_workflow_in_list(&mut list, edited).unwrap();
        assert_eq!(list.len(), 1);

        let _ = fs::remove_dir_all(&dir);
    }
}
