use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::fs;
use std::path::PathBuf;

use crate::storage;

pub type PlaybookMap = BTreeMap<String, PlaybookEntry>;

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RouteStats {
    pub success_count: u32,
    pub fail_count: u32,
    pub consecutive_fails: u32,
    pub last_used_at: i64,
    pub status: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MemoryMeta {
    pub success_count: u32,
    pub fail_count: u32,
    pub consecutive_fails: u32,
    pub updated_at: i64,
    pub last_used_at: i64,
    pub status: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub previous_briefing: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PlaybookEntry {
    pub app_key: String,
    #[serde(default)]
    pub aliases: Vec<String>,
    #[serde(default)]
    pub exe_names: Vec<String>,
    #[serde(default)]
    pub briefing: String,
    #[serde(default)]
    pub verified_routes: Vec<String>,
    #[serde(default)]
    pub user_tips: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub route_stats: Option<BTreeMap<String, RouteStats>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub briefing_meta: Option<MemoryMeta>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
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
    #[serde(default = "default_version")]
    pub version: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub previous_steps: Option<Vec<String>>,
    #[serde(default)]
    pub auto_learned: bool,
    #[serde(default)]
    pub updated_at: i64,
    #[serde(default)]
    pub success_count: u32,
    #[serde(default)]
    pub drift_count: u32,
    #[serde(default = "default_true")]
    pub enabled: bool,
}

fn default_version() -> u32 {
    1
}

fn default_true() -> bool {
    true
}

const GENERIC_HOST_EXES: &[&str] = &[
    "chrome.exe",
    "msedge.exe",
    "firefox.exe",
    "explorer.exe",
    "electron.exe",
    "javaw.exe",
    "python.exe",
    "cmd.exe",
    "powershell.exe",
    "pwsh.exe",
    "windowsterminal.exe",
];

fn playbooks_path() -> Result<PathBuf, String> {
    Ok(storage::data_dir()?.join("playbooks.json"))
}

fn workflows_path() -> Result<PathBuf, String> {
    Ok(storage::data_dir()?.join("workflows.json"))
}

fn filter_non_host_exes(exes: Vec<String>) -> Vec<String> {
    exes.into_iter()
        .map(|e| e.trim().to_string())
        .filter(|e| !e.is_empty())
        .filter(|e| {
            let lower = e.to_ascii_lowercase();
            !GENERIC_HOST_EXES.contains(&lower.as_str())
        })
        .collect()
}

pub fn load_playbooks() -> Result<PlaybookMap, String> {
    let path = playbooks_path()?;
    if !path.exists() {
        return Ok(BTreeMap::new());
    }
    let raw = fs::read_to_string(&path).map_err(|e| format!("读取 playbooks.json 失败: {e}"))?;
    serde_json::from_str(&raw).map_err(|e| format!("解析 playbooks.json 失败: {e}"))
}

pub fn save_playbooks(books: &PlaybookMap) -> Result<(), String> {
    let bytes = serde_json::to_vec_pretty(books)
        .map_err(|e| format!("序列化 playbooks.json 失败: {e}"))?;
    storage::write_atomic(&playbooks_path()?, &bytes)
}

pub fn update_playbook(key: String, replacement: Option<PlaybookEntry>) -> Result<PlaybookMap, String> {
    let mut books = load_playbooks().unwrap_or_default();
    match replacement {
        Some(mut entry) => {
            entry.app_key = key.clone();
            entry.exe_names = filter_non_host_exes(entry.exe_names);
            books.insert(key, entry);
        }
        None => {
            books.remove(&key);
        }
    }
    save_playbooks(&books)?;
    Ok(books)
}

pub fn reset_playbook_health(key: &str) -> Result<PlaybookMap, String> {
    let mut books = load_playbooks().unwrap_or_default();
    if let Some(entry) = books.get_mut(key) {
        if let Some(meta) = entry.briefing_meta.as_mut() {
            meta.consecutive_fails = 0;
            meta.status = "active".to_string();
            meta.updated_at = chrono::Utc::now().timestamp_millis();
        }
        if let Some(stats) = entry.route_stats.as_mut() {
            for s in stats.values_mut() {
                s.consecutive_fails = 0;
                s.status = "active".to_string();
            }
        }
    }
    save_playbooks(&books)?;
    Ok(books)
}

pub fn load_workflows() -> Result<Vec<WorkflowEntry>, String> {
    let path = workflows_path()?;
    if !path.exists() {
        return Ok(Vec::new());
    }
    let raw = fs::read_to_string(&path).map_err(|e| format!("读取 workflows.json 失败: {e}"))?;
    serde_json::from_str(&raw).map_err(|e| format!("解析 workflows.json 失败: {e}"))
}

pub fn save_workflows(wfs: &[WorkflowEntry]) -> Result<(), String> {
    let bytes = serde_json::to_vec_pretty(wfs)
        .map_err(|e| format!("序列化 workflows.json 失败: {e}"))?;
    storage::write_atomic(&workflows_path()?, &bytes)
}

pub fn upsert_workflow(mut wf: WorkflowEntry) -> Result<Vec<WorkflowEntry>, String> {
    let mut list = load_workflows().unwrap_or_default();
    wf.updated_at = chrono::Utc::now().timestamp_millis();
    if wf.id.trim().is_empty() {
        wf.id = uuid::Uuid::new_v4().to_string();
        wf.version = 1;
        list.push(wf);
    } else if let Some(existing) = list.iter_mut().find(|x| x.id == wf.id) {
        if existing.steps != wf.steps {
            wf.previous_steps = Some(existing.steps.clone());
            wf.version = existing.version.saturating_add(1);
        }
        *existing = wf;
    } else {
        list.push(wf);
    }
    save_workflows(&list)?;
    Ok(list)
}

pub fn delete_workflow(id: &str) -> Result<Vec<WorkflowEntry>, String> {
    let mut list = load_workflows().unwrap_or_default();
    list.retain(|w| w.id != id);
    save_workflows(&list)?;
    Ok(list)
}

pub fn clear_all_memory() -> Result<(), String> {
    save_playbooks(&BTreeMap::new())?;
    save_workflows(&[])?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn non_host_exe_filter_strips_generic_hosts() {
        let input = vec![
            "chrome.exe".to_string(),
            "Explorer.EXE".to_string(),
            "wechat.exe".to_string(),
            "Code.exe".to_string(),
            "powershell.exe".to_string(),
        ];
        let filtered = filter_non_host_exes(input);
        assert_eq!(filtered, vec!["wechat.exe", "Code.exe"]);
    }
}
