pub mod trace;

use chrono::Local;
use serde::{Deserialize, Serialize};
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::PathBuf;
use std::sync::{Mutex, OnceLock};

use crate::model::{Action, ToolReceipt};
use crate::storage;

/// Process-wide mutex protecting read-modify-write transactions on `usage-summary.json`
/// and `usage.jsonl` so concurrent Controller / Planner / Learner accounting never loses cost (P1-08).
static USAGE_IO_LOCK: OnceLock<Mutex<()>> = OnceLock::new();

fn usage_io_lock() -> &'static Mutex<()> {
    USAGE_IO_LOCK.get_or_init(|| Mutex::new(()))
}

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
pub struct CategoryUsageBucket {
    pub category: String, // "controller" | "planner" | "learning"
    pub calls: u64,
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
    #[serde(default)]
    pub by_category: Vec<CategoryUsageBucket>,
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
            by_category: Vec::new(),
            recent_tasks: Vec::new(),
        }
    }
}

/// Lightweight per-task memory usage record persisted in `meta.json` for attribution (DESIGN.md §6.5).
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MemoryUsageRecord {
    pub memory_id: String,
    pub scope: String,
    #[serde(default)]
    pub app_key: String,
    pub injected_at: i64,
    #[serde(default)]
    pub matched_steps: Vec<u32>,
    #[serde(default)]
    pub outcome: String, // "injected" | "adopted" | "bypassed"
}

/// Model-agnostic Trace Schema (`traces/<task-id>/meta.json` + `trace.jsonl`).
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
    /// Irreversible privacy learning eligibility (defaults to `false` on legacy traces!).
    #[serde(default)]
    pub learning_eligible: bool,
    #[serde(default)]
    pub privacy_touched: bool,
    #[serde(default)]
    pub involved_apps: Vec<String>,
    #[serde(default)]
    pub memory_usage: Vec<MemoryUsageRecord>,
}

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

/// Reference per-1M-token CNY pricing `(input_cny_per_1m, output_cny_per_1m)`.
/// Returns `None` for unknown models so UI accurately shows "费用未知".
pub fn estimate_cost_cny(model: &str, input_tokens: u64, output_tokens: u64) -> Option<f64> {
    let m = model.to_ascii_lowercase();
    let (in_per_m, out_per_m) = if m.contains("omni-flash") {
        (2.0, 6.0)
    } else if m.contains("omni-plus") || m.contains("omni-turbo") {
        (4.0, 12.0)
    } else if m.contains("minicpm-o") || m.contains("minicpm-v") {
        (2.0, 6.0)
    } else if m.contains("minimax-m4") || m.contains("minimax-m3") {
        (2.0, 8.0)
    } else if m.contains("qwen") && m.contains("max") {
        (2.4, 9.6)
    } else if m.contains("deepseek") {
        (2.0, 8.0)
    } else if m.contains("gpt-realtime") {
        (36.0, 144.0)
    } else if m.contains("ollama") {
        (0.0, 0.0)
    } else {
        return None;
    };

    let cost = (input_tokens as f64 / 1_000_000.0) * in_per_m
        + (output_tokens as f64 / 1_000_000.0) * out_per_m;
    Some(cost)
}

fn usage_summary_path() -> Result<PathBuf, String> {
    Ok(storage::data_dir()?.join("usage-summary.json"))
}

fn usage_jsonl_path() -> Result<PathBuf, String> {
    Ok(storage::data_dir()?.join("usage.jsonl"))
}

fn load_usage_stats_unlocked() -> UsageStatsSnapshot {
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

pub fn load_usage_stats() -> UsageStatsSnapshot {
    let _g = usage_io_lock().lock().unwrap();
    load_usage_stats_unlocked()
}

pub fn save_usage_stats(stats: &UsageStatsSnapshot) -> Result<(), String> {
    let bytes = serde_json::to_vec_pretty(stats)
        .map_err(|e| format!("序列化用量统计失败: {e}"))?;
    storage::write_atomic(&usage_summary_path()?, &bytes)
}

pub fn reset_usage_stats() -> Result<UsageStatsSnapshot, String> {
    let _g = usage_io_lock().lock().unwrap();
    let fresh = UsageStatsSnapshot::default();
    save_usage_stats(&fresh)?;
    if let Ok(p) = usage_jsonl_path() {
        let _ = fs::remove_file(p);
    }
    Ok(fresh)
}

/// Records a single model call into `usage.jsonl` and updates `usage-summary.json`
/// under the default `"controller"` category.
pub fn record_model_usage(
    provider_id: &str,
    model: &str,
    input_tokens: u64,
    output_tokens: u64,
) -> (UsageStatsSnapshot, Option<f64>) {
    record_model_usage_with_category("controller", provider_id, model, input_tokens, output_tokens)
}

/// Records a single model call tagged by usage category (`"controller"` | `"planner"` | `"learning"`).
pub fn record_model_usage_with_category(
    category: &str,
    provider_id: &str,
    model: &str,
    input_tokens: u64,
    output_tokens: u64,
) -> (UsageStatsSnapshot, Option<f64>) {
    let _g = usage_io_lock().lock().unwrap();
    let mut snap = load_usage_stats_unlocked();
    let total = input_tokens.saturating_add(output_tokens);
    let cost_opt = estimate_cost_cny(model, input_tokens, output_tokens);
    let cost = cost_opt.unwrap_or(0.0);

    snap.today_input_tokens = snap.today_input_tokens.saturating_add(input_tokens);
    snap.today_output_tokens = snap.today_output_tokens.saturating_add(output_tokens);
    snap.today_total_tokens = snap.today_total_tokens.saturating_add(total);
    snap.today_cost_cny += cost;

    snap.total_calls = snap.total_calls.saturating_add(1);
    snap.total_input_tokens = snap.total_input_tokens.saturating_add(input_tokens);
    snap.total_output_tokens = snap.total_output_tokens.saturating_add(output_tokens);
    snap.total_tokens = snap.total_tokens.saturating_add(total);
    snap.total_cost_cny += cost;

    if let Some(bucket) = snap
        .by_model
        .iter_mut()
        .find(|b| b.provider_id == provider_id && b.model == model)
    {
        bucket.calls += 1;
        bucket.input_tokens += input_tokens;
        bucket.output_tokens += output_tokens;
        bucket.total_tokens += total;
        bucket.estimated_cost_cny += cost;
        bucket.price_known = bucket.price_known && cost_opt.is_some();
    } else {
        snap.by_model.push(ModelUsageBucket {
            price_known: cost_opt.is_some(),
            provider_id: provider_id.to_string(),
            model: model.to_string(),
            calls: 1,
            input_tokens,
            output_tokens,
            total_tokens: total,
            estimated_cost_cny: cost,
        });
    }

    if let Some(cb) = snap.by_category.iter_mut().find(|c| c.category == category) {
        cb.calls += 1;
        cb.input_tokens += input_tokens;
        cb.output_tokens += output_tokens;
        cb.total_tokens += total;
        cb.estimated_cost_cny += cost;
    } else {
        snap.by_category.push(CategoryUsageBucket {
            category: category.to_string(),
            calls: 1,
            input_tokens,
            output_tokens,
            total_tokens: total,
            estimated_cost_cny: cost,
        });
    }

    let _ = save_usage_stats(&snap);

    if let Ok(path) = usage_jsonl_path() {
        let entry = serde_json::json!({
            "ts": chrono::Utc::now().timestamp_millis(),
            "date": snap.today_date,
            "category": category,
            "providerId": provider_id,
            "model": model,
            "inputTokens": input_tokens,
            "outputTokens": output_tokens,
            "estimatedCostCny": cost_opt,
        });
        if let Ok(mut f) = OpenOptions::new().create(true).append(true).open(path) {
            let _ = writeln!(f, "{}", entry);
        }
    }

    (snap, cost_opt)
}

/// Appends a finished task record to `recent_tasks` (capped at 40) and persists the snapshot.
pub fn record_task_summary(
    task: String,
    engine: String,
    steps: u32,
    input_tokens: u64,
    output_tokens: u64,
    estimated_cost_cny: f64,
    unknown_calls: u64,
) -> UsageStatsSnapshot {
    let _g = usage_io_lock().lock().unwrap();
    let mut snap = load_usage_stats_unlocked();
    let rec = TaskUsageRecord {
        accounting: if unknown_calls > 0 {
            Some(TaskAccounting { unknown_calls })
        } else {
            None
        },
        timestamp: chrono::Utc::now().timestamp_millis(),
        date: Local::now().format("%Y-%m-%d %H:%M").to_string(),
        task,
        engine,
        steps,
        input_tokens,
        output_tokens,
        total_tokens: input_tokens.saturating_add(output_tokens),
        estimated_cost_cny,
    };
    snap.recent_tasks.insert(0, rec);
    snap.recent_tasks.truncate(40);
    let _ = save_usage_stats(&snap);
    snap
}
