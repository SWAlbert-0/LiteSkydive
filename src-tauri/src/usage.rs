use crate::config::config_path;
use serde::{Deserialize, Serialize};
use std::cell::RefCell;
use std::collections::HashMap;
use std::fs;
use std::future::Future;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use tauri::{AppHandle, Emitter};

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct UsageDetail {
    pub input_tokens: u64,
    pub output_tokens: u64,
    /// `None` means the provider omitted cache-hit fields ("unknown"), never treated as 0.
    pub cached_tokens: Option<u64>,
}

#[derive(Debug, Clone, Default)]
pub struct StageTimings {
    pub task_id: u64,
    pub role: &'static str,
    pub session_reused: bool,
    pub capture_ms: u64,
    pub ocr_ms: u64,
    pub send_ms: u64,
    pub first_output_ms: Option<u64>,
    pub first_action_ms: Option<u64>,
    pub review_ms: u64,
    pub exec_ms: u64,
    pub end_ms: u64,
    pub input_tokens: u64,
    pub output_tokens: u64,
    pub cached_tokens: Option<u64>,
    pub retries: u32,
}

impl StageTimings {
    pub fn format_log(&self) -> String {
        let cache = self
            .cached_tokens
            .map(|v| v.to_string())
            .unwrap_or_else(|| "unknown".to_string());
        let first_out = self
            .first_output_ms
            .map(|v| v.to_string())
            .unwrap_or_else(|| "unknown".to_string());
        let first_act = self
            .first_action_ms
            .map(|v| v.to_string())
            .unwrap_or_else(|| "unknown".to_string());
        format!(
            "[telemetry] task={} role={} session={} cap_ms={} ocr_ms={} send_ms={} first_out_ms={} first_act_ms={} review_ms={} exec_ms={} end_ms={} in={} out={} cache={} retries={}",
            self.task_id,
            self.role,
            if self.session_reused { "reused" } else { "cold" },
            self.capture_ms,
            self.ocr_ms,
            self.send_ms,
            first_out,
            first_act,
            self.review_ms,
            self.exec_ms,
            self.end_ms,
            self.input_tokens,
            self.output_tokens,
            cache,
            self.retries
        )
    }
}

fn measured(value: Option<u64>) -> String {
    value.map_or_else(|| "unknown".into(), |v| v.to_string())
}

// Keep StageTimings for the independent voice session and its original log format.
// A desktop turn starts before capture and ends when its guard leaves the loop.
#[derive(Clone, Copy, PartialEq, Eq, Hash)]
#[allow(dead_code)] // Some producers cannot yet measure the individual OCR/encode stages.
pub enum Stage {
    Review,
    Exec,
    Wait,
    Verify,
    Probe,
    Uia,
    Encode,
    OcrQueue,
    Ocr,
}

#[derive(Default)]
struct Interval {
    active: usize,
    started: Option<Instant>,
    elapsed: Duration,
}

impl Interval {
    fn elapsed_at(&self, now: Instant) -> Duration {
        self.elapsed
            + self
                .started
                .map_or(Duration::ZERO, |t| now.saturating_duration_since(t))
    }
}

type Intervals = Arc<Mutex<HashMap<Stage, Interval>>>;

/// Repeated measurements accumulate. Overlapping measurements of the same stage
/// count wall time once, including when a future is dropped in the middle of a stage.
#[must_use]
pub struct StageTimer {
    intervals: Intervals,
    stage: Stage,
}

impl Drop for StageTimer {
    fn drop(&mut self) {
        let mut intervals = self.intervals.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(interval) = intervals.get_mut(&self.stage) {
            interval.active -= 1;
            if interval.active == 0 {
                interval.elapsed = interval.elapsed_at(Instant::now());
                interval.started = None;
            }
        }
    }
}

#[must_use]
pub struct TurnGuard {
    task_id: u64,
    revision: u64,
    request: u64,
    role: &'static str,
    cancelled: Arc<AtomicBool>,
    started: Instant,
    sent: Option<Instant>,
    intervals: Intervals,
    first_input_ms: Option<u64>,
    inputs: u64,
    usage: Option<UsageDetail>,
    estimated: bool,
    log: fn(&str),
    pub session_reused: Option<bool>,
    pub connection_id: Option<u64>,
    pub capture_ms: Option<u64>,
    pub ocr_ms: Option<u64>,
    pub send_ms: Option<u64>,
    pub headers_ms: Option<u64>,
    pub first_output_ms: Option<u64>,
    pub first_action_ms: Option<u64>,
    pub response_ms: Option<u64>,
    pub retries: u64,
    pub outcome: &'static str,
}

impl TurnGuard {
    pub fn new(job: &crate::lifecycle::Job, request: u64, role: &'static str) -> Self {
        Self {
            task_id: job.id,
            revision: job.revision.load(Ordering::SeqCst),
            request,
            role,
            cancelled: job.cancel.clone(),
            started: Instant::now(),
            sent: None,
            intervals: Default::default(),
            first_input_ms: None,
            inputs: 0,
            usage: None,
            estimated: false,
            log: crate::agent::append_agent_log,
            session_reused: None,
            connection_id: None,
            capture_ms: None,
            ocr_ms: None,
            send_ms: None,
            headers_ms: None,
            first_output_ms: None,
            first_action_ms: None,
            response_ms: None,
            retries: 0,
            outcome: "early_exit",
        }
    }

    pub fn stage(&self, stage: Stage) -> StageTimer {
        self.stage_at(stage, Instant::now())
    }

    fn stage_at(&self, stage: Stage, now: Instant) -> StageTimer {
        let mut intervals = self.intervals.lock().unwrap_or_else(|e| e.into_inner());
        let interval = intervals.entry(stage).or_default();
        interval.started.get_or_insert(now);
        interval.active += 1;
        StageTimer {
            intervals: self.intervals.clone(),
            stage,
        }
    }

    pub fn encoded(&self, elapsed_ms: u64) {
        self.intervals
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .entry(Stage::Encode)
            .or_default()
            .elapsed = Duration::from_millis(elapsed_ms);
    }

    pub fn request_started(&mut self) {
        self.sent.get_or_insert_with(Instant::now);
    }

    pub fn input_count(&self) -> u64 {
        self.inputs
    }

    /// Call only after a successful native action. Waits and proposals are not inputs.
    pub fn input_succeeded(&mut self) {
        let now = Instant::now();
        self.inputs += 1;
        self.first_input_ms
            .get_or_insert(now.duration_since(self.started).as_millis() as u64);
        let _ = TASK.try_with(|task| {
            let mut task = task.borrow_mut();
            let ms = now.duration_since(task.started).as_millis() as u64;
            task.totals.first_input_ms.get_or_insert(ms);
        });
    }

    pub fn record_usage(
        &mut self,
        app: Option<&AppHandle>,
        provider_id: &str,
        model: &str,
        detail: UsageDetail,
        estimated: bool,
    ) -> f64 {
        self.usage = Some(detail);
        self.estimated = estimated;
        record_usage(app, provider_id, model, detail, self.retries, estimated)
    }

    fn format_log(&self, now: Instant) -> String {
        let intervals = self.intervals.lock().unwrap_or_else(|e| e.into_inner());
        let ms = |stage| {
            intervals
                .get(&stage)
                .map(|v| v.elapsed_at(now).as_millis() as u64)
        };
        let session = match self.session_reused {
            Some(true) => "reused",
            Some(false) => "cold",
            None => "unknown",
        };
        let usage = self
            .usage
            .filter(|u| u.input_tokens > 0 || u.output_tokens > 0);
        let source = match usage {
            None => "unknown",
            Some(_) if self.estimated => "estimated",
            Some(_) => "reported",
        };
        let outcome = if self.cancelled.load(Ordering::SeqCst) {
            "cancelled"
        } else {
            self.outcome
        };
        // Transport milestones are relative to request start. First input and end
        // are relative to observation start. Missing stages must not read as zero.
        format!(
            concat!(
                "[telemetry] task={} role={} session={} request={} rev={} connection={} sent={} ",
                "observe_ms={} cap_ms={} encode_ms={} ocr_queue_ms={} ocr_ms={} uia_ms={} probe_ms={} ",
                "send_ms={} headers_ms={} first_out_ms={} first_act_ms={} response_ms={} ",
                "review_ms={} exec_ms={} first_input_ms={} inputs={} wait_ms={} verify_ms={} end_ms={} ",
                "in={} out={} cache={} usage={} retries={} outcome={}"
            ),
            self.task_id, self.role, session, self.request, self.revision,
            measured(self.connection_id), self.sent.is_some(),
            measured(self.sent.map(|t| t.duration_since(self.started).as_millis() as u64)),
            measured(self.capture_ms), measured(ms(Stage::Encode)), measured(ms(Stage::OcrQueue)),
            measured(self.ocr_ms.or_else(|| ms(Stage::Ocr))), measured(ms(Stage::Uia)),
            measured(ms(Stage::Probe)), measured(self.send_ms), measured(self.headers_ms),
            measured(self.first_output_ms), measured(self.first_action_ms), measured(self.response_ms),
            measured(ms(Stage::Review)), measured(ms(Stage::Exec)), measured(self.first_input_ms),
            self.inputs, measured(ms(Stage::Wait)), measured(ms(Stage::Verify)),
            now.duration_since(self.started).as_millis(), measured(usage.map(|u| u.input_tokens)),
            measured(usage.map(|u| u.output_tokens)), measured(usage.and_then(|u| u.cached_tokens)),
            source, self.retries, outcome,
        )
    }
}

// An auxiliary request may be cancelled when the user steers, or time out before
// the provider returns usage. In both cases its cost stays explicitly unknown.
pub(crate) struct AuxiliaryCall;
impl AuxiliaryCall {
    pub fn start(retry: bool) -> Self {
        let _ = TASK.try_with(|account| {
            let mut a = account.borrow_mut();
            a.totals.unknown_calls += 1;
            if retry {
                a.totals.retries += 1;
            }
        });
        Self
    }
    pub fn received(self) {
        let _ = TASK.try_with(|account| {
            let mut a = account.borrow_mut();
            a.totals.unknown_calls = a.totals.unknown_calls.saturating_sub(1);
        });
    }
}

impl Drop for TurnGuard {
    fn drop(&mut self) {
        let _ = TASK.try_with(|task| {
            let mut task = task.borrow_mut();
            task.totals.retries += self.retries;
            if self.sent.is_some() && self.usage.is_none() {
                // A failed or cancelled request may still incur provider charges.
                task.totals.unknown_calls += 1;
            }
        });
        (self.log)(&self.format_log(Instant::now()));
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
#[serde(rename_all = "camelCase")]
pub struct ModelUsageBucket {
    pub provider_id: String,
    pub model: String,
    pub calls: u64,
    pub input_tokens: u64,
    pub output_tokens: u64,
    pub total_tokens: u64,
    pub estimated_cost_cny: f64,
    #[serde(default)]
    pub cached_tokens_known: u64,
    #[serde(default)]
    pub cache_unknown_calls: u64,
    #[serde(default)]
    pub retries: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
#[serde(rename_all = "camelCase")]
pub struct TaskUsageRecord {
    pub timestamp: u64,
    pub date: String,
    pub task: String,
    pub engine: String,
    pub steps: usize,
    pub input_tokens: u64,
    pub output_tokens: u64,
    pub total_tokens: u64,
    pub estimated_cost_cny: f64,
    // Pre-17 records only covered the primary model. Keep that scope distinguishable.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    accounting: Option<TaskAccounting>,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
#[serde(rename_all = "camelCase")]
struct TaskAccounting {
    task_id: u64,
    reported_calls: u64,
    estimated_calls: u64,
    unknown_calls: u64,
    retries: u64,
    first_input_ms: Option<u64>,
}

struct TaskAccount {
    app: Option<AppHandle>,
    started: Instant,
    record: TaskUsageRecord,
    totals: TaskAccounting,
}

// Only the foreground future inherits this scope. A separately spawned background
// distillation (or voice session) still contributes to global usage, never to this task.
tokio::task_local! { static TASK: RefCell<TaskAccount>; }

pub async fn task_scope<F: Future>(app: &AppHandle, task_id: u64, task: &str, run: F) -> F::Output {
    let account = TaskAccount {
        app: Some(app.clone()),
        started: Instant::now(),
        record: TaskUsageRecord {
            task: task.chars().take(60).collect(),
            ..Default::default()
        },
        totals: TaskAccounting {
            task_id,
            ..Default::default()
        },
    };
    TASK.scope(RefCell::new(account), run).await
}

impl TaskAccount {
    fn add(&mut self, detail: UsageDetail, cost: f64, estimated: bool) {
        if detail.input_tokens == 0 && detail.output_tokens == 0 {
            self.totals.unknown_calls += 1;
            return;
        }
        if estimated {
            self.totals.estimated_calls += 1;
        } else {
            self.totals.reported_calls += 1;
        }
        self.record.input_tokens += detail.input_tokens;
        self.record.output_tokens += detail.output_tokens;
        self.record.total_tokens += detail.input_tokens + detail.output_tokens;
        self.record.estimated_cost_cny += cost;
    }

    fn format_log(&self) -> String {
        format!(
            concat!(
                "[task_usage] task={} duration_ms={} first_input_ms={} reported_calls={} ",
                "estimated_calls={} unknown_calls={} retries={} known_in={} known_out={} ",
                "known_cost_cny={:.9} background=excluded"
            ),
            self.totals.task_id,
            self.started.elapsed().as_millis(),
            measured(self.totals.first_input_ms),
            self.totals.reported_calls,
            self.totals.estimated_calls,
            self.totals.unknown_calls,
            self.totals.retries,
            self.record.input_tokens,
            self.record.output_tokens,
            self.record.estimated_cost_cny,
        )
    }
}

impl Drop for TaskAccount {
    fn drop(&mut self) {
        let Some(app) = self.app.as_ref() else { return };
        crate::agent::append_agent_log(&self.format_log());
        if self.record.engine.is_empty() {
            // No normal summary (an error, cancellation or dropped future). Do not
            // create empty history entries or retain the unfinished task's text.
            if self.totals.reported_calls + self.totals.estimated_calls + self.totals.unknown_calls
                == 0
            {
                return;
            }
            self.record.engine = "desktop".into();
            self.record.task = "未完成的任务".into();
        }
        self.record.timestamp = current_epoch_secs();
        self.record.date = current_date_str();
        self.record.accounting = Some(std::mem::take(&mut self.totals));
        save_task_record(Some(app), std::mem::take(&mut self.record));
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
#[serde(rename_all = "camelCase")]
struct PersistedUsage {
    today_date: String,
    today_input_tokens: u64,
    today_output_tokens: u64,
    today_cost_cny: f64,
    total_calls: u64,
    total_input_tokens: u64,
    total_output_tokens: u64,
    total_cost_cny: f64,
    by_model: HashMap<String, ModelUsageBucket>,
    recent_tasks: Vec<TaskUsageRecord>,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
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

static USAGE_STORE: OnceLock<Mutex<PersistedUsage>> = OnceLock::new();

fn usage_file_path() -> PathBuf {
    config_path()
        .parent()
        .map(|p| p.join("usage_stats.json"))
        .unwrap_or_else(|| PathBuf::from("usage_stats.json"))
}

fn current_epoch_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

/// Computes local YYYY-MM-DD (UTC+8 friendly civil date without extra crates).
fn current_date_str() -> String {
    let secs = current_epoch_secs() + 8 * 3600;
    let days = (secs / 86_400) as i64;
    // Howard Hinnant civil-from-days algorithm
    let z = days + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = (z - era * 146_097) as u64;
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146_096) / 365;
    let y = (yoe as i64) + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = if m <= 2 { y + 1 } else { y };
    format!("{y:04}-{m:02}-{d:02}")
}

/// Reference unit price in CNY (¥) per 1,000,000 tokens `(input_price, output_price)`.
/// Local Ollama / vLLM models are ¥0.00.
pub fn reference_price_cny_per_million(provider_id: &str, model: &str) -> (f64, f64) {
    if provider_id == "ollama" {
        return (0.0, 0.0);
    }
    let m = model.to_lowercase();
    if m.contains("omni-flash-realtime") || m.contains("omni-flash") {
        (1.8, 7.2)
    } else if m.contains("omni-plus") {
        (4.0, 12.0)
    } else if m.contains("qwen3.8-flash") || m.contains("qwen3.7-flash") || m.contains("flash") {
        (0.8, 3.2)
    } else if m.contains("qwen3.8-27b") || m.contains("gui-plus") {
        (2.5, 7.5)
    } else if m.contains("qwen4-max") || m.contains("qwen3.8-max") || m.contains("qwen-max") {
        (6.0, 24.0)
    } else if m.contains("deepseek-reasoner") {
        (4.0, 16.0)
    } else if m.contains("deepseek") {
        (2.0, 8.0)
    } else if m.contains("doubao") || m.contains("ui-tars") {
        (2.0, 6.0)
    } else if m.contains("glm-4") {
        (3.0, 9.0)
    } else if m.contains("kimi") || m.contains("moonshot") {
        (4.0, 16.0)
    } else if m.contains("minimax-m4") {
        (3.0, 12.0)
    } else if m.contains("minimax") {
        (2.0, 8.0)
    } else if m.contains("gpt-5") || m.contains("gpt-4") {
        (18.0, 72.0)
    } else {
        (2.0, 8.0)
    }
}

pub fn estimate_cost_cny(
    provider_id: &str,
    model: &str,
    input_tokens: u64,
    output_tokens: u64,
) -> f64 {
    let (pin, pout) = reference_price_cny_per_million(provider_id, model);
    ((input_tokens as f64) * pin + (output_tokens as f64) * pout) / 1_000_000.0
}

fn load_persisted() -> PersistedUsage {
    let path = usage_file_path();
    let mut u = if let Ok(raw) = fs::read_to_string(&path) {
        let clean = raw.trim_start_matches('\u{feff}');
        serde_json::from_str::<PersistedUsage>(clean).unwrap_or_default()
    } else {
        PersistedUsage::default()
    };
    let today = current_date_str();
    if u.today_date != today {
        u.today_date = today;
        u.today_input_tokens = 0;
        u.today_output_tokens = 0;
        u.today_cost_cny = 0.0;
    }
    u
}

fn save_persisted(u: &PersistedUsage) {
    let path = usage_file_path();
    if let Some(parent) = path.parent() {
        let _ = fs::create_dir_all(parent);
    }
    if let Ok(json) = serde_json::to_string_pretty(u) {
        let _ = fs::write(path, json);
    }
}

fn store() -> &'static Mutex<PersistedUsage> {
    USAGE_STORE.get_or_init(|| Mutex::new(load_persisted()))
}

fn build_snapshot(u: &PersistedUsage) -> UsageStatsSnapshot {
    let mut by_model: Vec<ModelUsageBucket> = u.by_model.values().cloned().collect();
    by_model.sort_by(|a, b| b.total_tokens.cmp(&a.total_tokens));
    UsageStatsSnapshot {
        today_date: u.today_date.clone(),
        today_input_tokens: u.today_input_tokens,
        today_output_tokens: u.today_output_tokens,
        today_total_tokens: u.today_input_tokens + u.today_output_tokens,
        today_cost_cny: u.today_cost_cny,
        total_calls: u.total_calls,
        total_input_tokens: u.total_input_tokens,
        total_output_tokens: u.total_output_tokens,
        total_tokens: u.total_input_tokens + u.total_output_tokens,
        total_cost_cny: u.total_cost_cny,
        by_model,
        recent_tasks: u.recent_tasks.clone(),
    }
}

/// Extracts input, output, and optional cache-hit tokens from OpenAI-compatible HTTP `usage` JSON.
/// When the provider omits cache fields, `cached_tokens` is `None` (reported as unknown).
pub fn extract_http_usage_detail(body: &serde_json::Value) -> UsageDetail {
    let input_tokens = body
        .pointer("/usage/prompt_tokens")
        .or_else(|| body.pointer("/usage/input_tokens"))
        .and_then(|v| v.as_u64())
        .unwrap_or(0);
    let output_tokens = body
        .pointer("/usage/completion_tokens")
        .or_else(|| body.pointer("/usage/output_tokens"))
        .and_then(|v| v.as_u64())
        .unwrap_or(0);
    let cached_tokens = body
        .pointer("/usage/prompt_tokens_details/cached_tokens")
        .or_else(|| body.pointer("/usage/input_tokens_details/cached_tokens"))
        .or_else(|| body.pointer("/usage/prompt_cache_hit_tokens"))
        .or_else(|| body.pointer("/usage/cache_read_input_tokens"))
        .and_then(|v| v.as_u64());
    UsageDetail {
        input_tokens,
        output_tokens,
        cached_tokens,
    }
}

/// Extracts `(input_tokens, output_tokens)` from standard OpenAI-compatible HTTP `usage` JSON.
pub fn extract_http_usage(body: &serde_json::Value) -> (u64, u64) {
    let d = extract_http_usage_detail(body);
    (d.input_tokens, d.output_tokens)
}

/// Extracts input, output, and optional cache-hit tokens from Bailian/OpenAI Realtime WS `response.done`.
pub fn extract_realtime_usage_detail(event_json: &serde_json::Value) -> UsageDetail {
    let input_tokens = event_json
        .pointer("/response/usage/input_tokens")
        .or_else(|| event_json.pointer("/response/usage/prompt_tokens"))
        .and_then(|v| v.as_u64())
        .unwrap_or(0);
    let output_tokens = event_json
        .pointer("/response/usage/output_tokens")
        .or_else(|| event_json.pointer("/response/usage/completion_tokens"))
        .and_then(|v| v.as_u64())
        .unwrap_or(0);
    let cached_tokens = event_json
        .pointer("/response/usage/input_token_details/cached_tokens")
        .or_else(|| event_json.pointer("/response/usage/input_tokens_details/cached_tokens"))
        .or_else(|| event_json.pointer("/response/usage/prompt_tokens_details/cached_tokens"))
        .and_then(|v| v.as_u64());
    UsageDetail {
        input_tokens,
        output_tokens,
        cached_tokens,
    }
}

/// Extracts `(input_tokens, output_tokens)` from Bailian/OpenAI Realtime WS `response.done` event.
#[cfg(test)]
pub fn extract_realtime_usage(event_json: &serde_json::Value) -> (u64, u64) {
    let d = extract_realtime_usage_detail(event_json);
    (d.input_tokens, d.output_tokens)
}

pub fn record_role_usage(
    app: Option<&AppHandle>,
    provider_id: &str,
    model: &str,
    detail: UsageDetail,
    retries: u64,
) -> f64 {
    record_usage(app, provider_id, model, detail, retries, false)
}

fn record_usage(
    app: Option<&AppHandle>,
    provider_id: &str,
    model: &str,
    detail: UsageDetail,
    retries: u64,
    estimated: bool,
) -> f64 {
    let cost = estimate_cost_cny(
        provider_id,
        model,
        detail.input_tokens,
        detail.output_tokens,
    );
    let _ = TASK.try_with(|task| task.borrow_mut().add(detail, cost, estimated));
    if detail.input_tokens == 0 && detail.output_tokens == 0 {
        return 0.0;
    }
    let today = current_date_str();
    let snap = {
        let mut guard = store().lock().unwrap();
        if guard.today_date != today {
            guard.today_date = today;
            guard.today_input_tokens = 0;
            guard.today_output_tokens = 0;
            guard.today_cost_cny = 0.0;
        }
        guard.today_input_tokens += detail.input_tokens;
        guard.today_output_tokens += detail.output_tokens;
        guard.today_cost_cny += cost;
        guard.total_calls += 1;
        guard.total_input_tokens += detail.input_tokens;
        guard.total_output_tokens += detail.output_tokens;
        guard.total_cost_cny += cost;

        let bucket_key = format!("{provider_id}::{model}");
        let entry = guard
            .by_model
            .entry(bucket_key)
            .or_insert_with(|| ModelUsageBucket {
                provider_id: provider_id.to_string(),
                model: model.to_string(),
                ..Default::default()
            });
        entry.calls += 1;
        entry.input_tokens += detail.input_tokens;
        entry.output_tokens += detail.output_tokens;
        entry.total_tokens += detail.input_tokens + detail.output_tokens;
        entry.estimated_cost_cny += cost;
        if let Some(cached) = detail.cached_tokens {
            entry.cached_tokens_known += cached;
        } else {
            entry.cache_unknown_calls += 1;
        }
        entry.retries += retries;

        save_persisted(&guard);
        build_snapshot(&guard)
    };
    if let Some(a) = app {
        let _ = a.emit("usage-updated", &snap);
    }
    cost
}

pub fn record_llm_usage(
    app: Option<&AppHandle>,
    provider_id: &str,
    model: &str,
    input_tokens: u64,
    output_tokens: u64,
) -> f64 {
    record_role_usage(
        app,
        provider_id,
        model,
        UsageDetail {
            input_tokens,
            output_tokens,
            cached_tokens: None,
        },
        0,
    )
}

pub fn record_task_summary(
    app: Option<&AppHandle>,
    task: &str,
    engine: &str,
    steps: usize,
    input_tokens: u64,
    output_tokens: u64,
    estimated_cost_cny: f64,
) {
    if TASK
        .try_with(|task| {
            let mut task = task.borrow_mut();
            task.record.engine = engine.to_owned();
            task.record.steps = steps;
        })
        .is_ok()
    {
        // The enclosing task owns the one summary, including earlier fallback calls.
        return;
    }
    let rec = TaskUsageRecord {
        timestamp: current_epoch_secs(),
        date: current_date_str(),
        task: task.chars().take(60).collect(),
        engine: engine.to_string(),
        steps,
        input_tokens,
        output_tokens,
        total_tokens: input_tokens + output_tokens,
        estimated_cost_cny,
        accounting: None,
    };
    save_task_record(app, rec);
}

fn save_task_record(app: Option<&AppHandle>, rec: TaskUsageRecord) {
    let snap = {
        let mut guard = store().lock().unwrap_or_else(|e| e.into_inner());
        guard.recent_tasks.insert(0, rec);
        if guard.recent_tasks.len() > 25 {
            guard.recent_tasks.truncate(25);
        }
        save_persisted(&guard);
        build_snapshot(&guard)
    };
    if let Some(a) = app {
        let _ = a.emit("usage-updated", &snap);
    }
}

pub fn get_usage_snapshot() -> UsageStatsSnapshot {
    let mut guard = store().lock().unwrap();
    let today = current_date_str();
    if guard.today_date != today {
        guard.today_date = today;
        guard.today_input_tokens = 0;
        guard.today_output_tokens = 0;
        guard.today_cost_cny = 0.0;
        save_persisted(&guard);
    }
    build_snapshot(&guard)
}

pub fn reset_usage_stats(app: Option<&AppHandle>) -> UsageStatsSnapshot {
    let snap = {
        let mut guard = store().lock().unwrap();
        *guard = PersistedUsage {
            today_date: current_date_str(),
            ..Default::default()
        };
        save_persisted(&guard);
        build_snapshot(&guard)
    };
    if let Some(a) = app {
        let _ = a.emit("usage-updated", &snap);
    }
    snap
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::lifecycle::Job;

    #[test]
    fn independent_request_and_input_clocks_and_overlapping_review() {
        let job = Job::new();
        let mut turn = TurnGuard::new(&job, 42, "fast_eye");
        turn.log = |_| {};
        let sent = Instant::now();
        turn.started = sent - Duration::from_millis(90);
        turn.sent = Some(sent);
        turn.headers_ms = Some(100);
        turn.first_action_ms = Some(200);
        let review = turn.stage_at(Stage::Review, sent + Duration::from_millis(200));
        let nested = turn.stage_at(Stage::Review, sent + Duration::from_millis(400));
        let line = turn.format_log(sent + Duration::from_millis(5200));
        for field in [
            "request=42",
            "headers_ms=100",
            "observe_ms=90",
            "first_act_ms=200",
            "first_input_ms=unknown",
            "review_ms=5000",
            "exec_ms=unknown",
            "end_ms=5290",
            "send_ms=unknown",
            "usage=unknown",
            "session=unknown",
        ] {
            assert!(
                line.split_whitespace().any(|s| s == field),
                "{line} missing {field}"
            );
        }
        drop((review, nested));
        turn.input_succeeded();
        let first = turn.first_input_ms.unwrap();
        turn.input_succeeded();
        assert!(first >= 90);
        assert_eq!(turn.first_input_ms, Some(first));
        assert_eq!(turn.inputs, 2);
    }

    #[test]
    fn early_return_and_cancellation_settle_once_without_real_logging() {
        static LINES: Mutex<Vec<String>> = Mutex::new(Vec::new());
        fn run(job: &Job, id: u64) -> Result<(), ()> {
            let mut turn = TurnGuard::new(job, id, "realtime");
            turn.log = |line| LINES.lock().unwrap().push(line.into());
            turn.request_started();
            if id == 1 {
                turn.retries += 1;
                turn.outcome = "disconnected";
                return Err(());
            }
            let _review = turn.stage(Stage::Review);
            job.stop();
            Err(())?;
            Ok(())
        }
        let job = Job::new();
        assert!(run(&job, 1).is_err());
        assert!(run(&job, 2).is_err());
        let lines = LINES.lock().unwrap();
        assert_eq!(lines.len(), 2);
        assert!(lines[0].contains("retries=1 outcome=disconnected"));
        assert!(lines[1].contains("retries=0 outcome=cancelled"));
        assert!(!lines[1].contains("review_ms=unknown"));
    }

    #[tokio::test]
    async fn timeout_then_success_counts_one_unknown_attempt_and_one_retry() {
        let account = TaskAccount {
            app: None,
            started: Instant::now(),
            record: Default::default(),
            totals: Default::default(),
        };
        TASK.scope(RefCell::new(account), async {
            let _timed_out = AuxiliaryCall::start(false);
            AuxiliaryCall::start(true).received();
            TASK.with(|task| {
                let task = task.borrow();
                assert_eq!(task.totals.unknown_calls, 1);
                assert_eq!(task.totals.retries, 1);
            });
        })
        .await;
    }

    #[tokio::test]
    async fn task_usage_includes_auxiliary_roles_and_failed_attempts_but_not_spawned_work() {
        let job = Job::new();
        let account = TaskAccount {
            app: None,
            started: Instant::now(),
            record: TaskUsageRecord::default(),
            totals: TaskAccounting {
                task_id: job.id,
                ..Default::default()
            },
        };
        TASK.scope(RefCell::new(account), async {
            let detail = UsageDetail {
                input_tokens: 200,
                output_tokens: 10,
                cached_tokens: None,
            };
            TASK.with(|task| {
                task.borrow_mut().add(detail, 0.002, true);
                task.borrow_mut().add(detail, 0.001, false);
            });
            // No usage data and no global writes. A failed response and an interrupted
            // transport each contribute one unknown charge, never a zero-cost call.
            record_llm_usage(None, "test", "test", 0, 0);
            let mut turn = TurnGuard::new(&job, 43, "realtime");
            turn.log = |_| {};
            turn.request_started();
            turn.retries += 1;
            drop(turn);
            tokio::spawn(async { assert!(TASK.try_with(|_| ()).is_err()) })
                .await
                .unwrap();
            record_task_summary(None, "test", "http/test", 2, 200, 10, 0.001);
            TASK.with(|task| {
                let task = task.borrow();
                assert_eq!(task.record.engine, "http/test");
                assert_eq!(task.record.total_tokens, 420);
                assert_eq!(task.record.estimated_cost_cny, 0.003);
                assert_eq!(task.totals.reported_calls, 1);
                assert_eq!(task.totals.estimated_calls, 1);
                assert_eq!(task.totals.unknown_calls, 2);
                assert_eq!(task.totals.retries, 1);
                assert!(task
                    .format_log()
                    .contains("known_cost_cny=0.003000000 background=excluded"));
            });
        })
        .await;
    }

    #[test]
    fn old_task_record_does_not_claim_full_accounting() {
        let record: TaskUsageRecord = serde_json::from_value(serde_json::json!({
            "timestamp": 1, "date": "2026-12-23", "task": "test", "engine": "http/test",
            "steps": 1, "inputTokens": 10, "outputTokens": 2, "totalTokens": 12, "estimatedCostCny": 0.1
        })).unwrap();
        assert!(record.accounting.is_none());
        assert_eq!(record.total_tokens, 12);
    }

    #[test]
    fn parses_http_and_realtime_usage_and_estimates_cost() {
        let http_body = serde_json::json!({
            "usage": { "prompt_tokens": 1200, "completion_tokens": 80 }
        });
        assert_eq!(extract_http_usage(&http_body), (1200, 80));
        let http_detail = extract_http_usage_detail(&http_body);
        assert_eq!(http_detail.cached_tokens, None);

        let http_cached = serde_json::json!({
            "usage": {
                "prompt_tokens": 1200,
                "completion_tokens": 80,
                "prompt_tokens_details": { "cached_tokens": 900 }
            }
        });
        assert_eq!(
            extract_http_usage_detail(&http_cached).cached_tokens,
            Some(900)
        );

        let ws_evt = serde_json::json!({
            "type": "response.done",
            "response": { "usage": { "input_tokens": 2400, "output_tokens": 120 } }
        });
        assert_eq!(extract_realtime_usage(&ws_evt), (2400, 120));
        assert_eq!(extract_realtime_usage_detail(&ws_evt).cached_tokens, None);

        let ws_cached = serde_json::json!({
            "type": "response.done",
            "response": {
                "usage": {
                    "input_tokens": 2400,
                    "output_tokens": 120,
                    "input_token_details": { "cached_tokens": 1500 }
                }
            }
        });
        assert_eq!(
            extract_realtime_usage_detail(&ws_cached).cached_tokens,
            Some(1500)
        );

        let line = StageTimings {
            task_id: 7,
            role: "realtime",
            session_reused: true,
            capture_ms: 9,
            ocr_ms: 82,
            send_ms: 4,
            first_output_ms: Some(410),
            first_action_ms: Some(520),
            review_ms: 0,
            exec_ms: 35,
            end_ms: 560,
            input_tokens: 1600,
            output_tokens: 45,
            cached_tokens: None,
            retries: 0,
        }
        .format_log();
        assert!(line.contains("cache=unknown"));
        assert!(line.contains("session=reused"));
        assert!(line.contains("first_act_ms=520"));

        assert_eq!(
            estimate_cost_cny("ollama", "qwen2.5-vl:7b", 10000, 1000),
            0.0
        );
        assert!(estimate_cost_cny("bailian", "qwen3.8-omni-flash-realtime", 100_000, 10_000) > 0.1);
    }
}
