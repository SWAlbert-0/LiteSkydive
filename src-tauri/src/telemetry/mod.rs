use chrono::Local;
use serde::{Deserialize, Serialize};
use std::fs;
use std::path::PathBuf;

use crate::model::{Action, ToolReceipt};
use crate::storage;

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ModelUsageBucket {
    pub price_known: bool,
    pub provider_id: String,
    pub model: String,
    pub calls: u64,
    pub input_tokens: u64,
    pub output_tokens: u64,
    pub total_tokens: u64,
    pub estimated_cost_cny: f64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TaskAccounting {
    pub unknown_calls: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TaskUsageRecord {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub accounting: Option<TaskAccounting>,
    pub timestamp: i64,
    pub date: String,
    pub task: String,
    pub engine: String,
    pub steps: u32,
    pub input_tokens: u64,
    pub output_tokens: u64,
    pub total_tokens: u64,
    pub estimated_cost_cny: f64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct UsageStatsSnapshot {
    pub today_date: String,
    pub today_input_tokens: u64,
    pub today_output_tokens: u64,
    pub today_total_tokens: u64,
    pub today_cost_cny: f64,
    pub total_calls: u64,
    pub total_input_tokens: u64,
    pub total_output_tokens: u64,
    pub total_tokens: u64,
    pub total_cost_cny: f64,
    pub by_model: Vec<ModelUsageBucket>,
    pub recent_tasks: Vec<TaskUsageRecord>,
}

impl Default for UsageStatsSnapshot {
    fn default() -> Self {
        Self {
            today_date: Local::now().format("%Y-%m-%d").to_string(),
            today_input_tokens: 0,
            today_output_tokens: 0,
            today_total_tokens: 0,
            today_cost_cny: 0.0,
            total_calls: 0,
            total_input_tokens: 0,
            total_output_tokens: 0,
            total_tokens: 0,
            total_cost_cny: 0.0,
            by_model: Vec::new(),
            recent_tasks: Vec::new(),
        }
    }
}

/// Model-agnostic Trace Schema (`traces/<task-id>/meta.json` + `trace.jsonl`), prepared for M2.
#[allow(dead_code)]
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TraceMeta {
    pub task_id: String,
    pub goal: String,
    pub controller_provider: String,
    pub controller_model: String,
    pub controller_protocol: String,
    pub planner_model: Option<String>,
    pub screen_width: u32,
    pub screen_height: u32,
    pub started_at: i64,
    pub finished_at: Option<i64>,
    pub final_status: String,
    pub total_steps: u32,
    pub total_duration_ms: u64,
    pub total_tokens: u64,
    pub estimated_cost_cny: f64,
}

#[allow(dead_code)]
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TraceStepRecord {
    pub step: u32,
    pub revision: u64,
    pub timestamp: i64,
    pub thought_summary: String,
    pub action: Action,
    pub guard_verdict: String,
    pub receipt: ToolReceipt,
    pub capture_ms: u64,
    pub model_ms: u64,
    pub act_ms: u64,
    pub frame_before: Option<String>,
    pub frame_after: Option<String>,
}

fn usage_summary_path() -> Result<PathBuf, String> {
    Ok(storage::data_dir()?.join("usage-summary.json"))
}

pub fn load_usage_stats() -> UsageStatsSnapshot {
    let today = Local::now().format("%Y-%m-%d").to_string();
    let Ok(path) = usage_summary_path() else {
        return UsageStatsSnapshot::default();
    };
    if !path.exists() {
        return UsageStatsSnapshot::default();
    }
    let Ok(raw) = fs::read_to_string(&path) else {
        return UsageStatsSnapshot::default();
    };
    let mut snap: UsageStatsSnapshot = serde_json::from_str(&raw).unwrap_or_default();
    if snap.today_date != today {
        snap.today_date = today;
        snap.today_input_tokens = 0;
        snap.today_output_tokens = 0;
        snap.today_total_tokens = 0;
        snap.today_cost_cny = 0.0;
    }
    snap
}

pub fn save_usage_stats(stats: &UsageStatsSnapshot) -> Result<(), String> {
    let bytes = serde_json::to_vec_pretty(stats)
        .map_err(|e| format!("序列化用量统计失败: {e}"))?;
    storage::write_atomic(&usage_summary_path()?, &bytes)
}

pub fn reset_usage_stats() -> Result<UsageStatsSnapshot, String> {
    let fresh = UsageStatsSnapshot::default();
    save_usage_stats(&fresh)?;
    Ok(fresh)
}
