pub mod dreaming;
pub mod health;
pub mod learner;
pub mod learning_trace;
pub mod recall;

use chrono::{Local, Utc};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashSet};
use std::fs;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};

use crate::storage;

pub type PlaybookMap = BTreeMap<String, PlaybookEntry>;

/// Process-wide lock protecting every read-modify-write across memory JSON files
/// so background Learner/Dreaming tasks and UI edits never clobber one another.
static MEMORY_IO_LOCK: OnceLock<Mutex<()>> = OnceLock::new();

pub(crate) fn io_lock() -> &'static Mutex<()> {
    MEMORY_IO_LOCK.get_or_init(|| Mutex::new(()))
}

/// Decoupled provenance of a memory item (DESIGN.md §6.2).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum ExperienceSource {
    UserExplicit,
    Observed,
    #[default]
    Distilled,
    Consolidated,
}

/// Decoupled trust lifecycle of a memory item (DESIGN.md §6.2).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum ExperienceStatus {
    Candidate,
    #[default]
    Verified,
    Stable,
    Demoted,
    Quarantined,
}

impl ExperienceStatus {
    pub fn is_injectable_for_controller(self) -> bool {
        matches!(self, Self::Verified | Self::Stable)
    }

    pub fn is_usable_for_planner(self) -> bool {
        !matches!(self, Self::Quarantined)
    }
}

/// Structured evidence-backed experience item inside a `PlaybookEntry`.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ExperienceItem {
    #[serde(default = "new_uuid")]
    pub id: String,
    pub content: String,
    #[serde(default)]
    pub precondition: String,
    #[serde(default)]
    pub expected_signal: String,
    #[serde(default)]
    pub source: ExperienceSource,
    #[serde(default)]
    pub status: ExperienceStatus,
    /// Explicitly maintained or manually edited by user: NEVER overwritten, deleted,
    /// or merged away by automatic learning / Dreaming.
    #[serde(default)]
    pub user_locked: bool,
    #[serde(default)]
    pub evidence_summary: String,
    #[serde(default)]
    pub evidence_task_ids: Vec<String>,
    #[serde(default)]
    pub success_count: u32,
    #[serde(default)]
    pub fail_count: u32,
    #[serde(default)]
    pub consecutive_fails: u32,
    #[serde(default = "now_ms")]
    pub created_at: i64,
    #[serde(default = "now_ms")]
    pub updated_at: i64,
    #[serde(default)]
    pub last_used_at: i64,
    #[serde(default)]
    pub last_verified_at: i64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub previous_content: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub previous_precondition: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub auto_updated_at: Option<i64>,
}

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
    #[serde(default)]
    pub last_verified_at: i64,
    pub status: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub previous_briefing: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PlaybookEntry {
    /// Stable ID allowing L2 `WorkflowEntry.playbook_refs` to link cleanly to L1 playbooks.
    /// Uses empty default on deserialize so `ensure_migrated()` assigns a deterministic ID for legacy entries (P1-03).
    #[serde(default)]
    pub id: String,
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
    /// V1.1 structured experience entries (source/status decoupled, with evidence & version backup).
    #[serde(default)]
    pub experiences: Vec<ExperienceItem>,
    #[serde(default)]
    pub user_locked: bool,
    #[serde(default)]
    pub updated_at: i64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub route_stats: Option<BTreeMap<String, RouteStats>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub briefing_meta: Option<MemoryMeta>,
}

impl PlaybookEntry {
    /// Backfills structured `experiences` from legacy `verified_routes` / `user_tips` using
    /// **deterministic IDs** (P1-03) so repeated loads before first save ALWAYS match on edit/delete.
    pub fn ensure_migrated(&mut self) {
        if self.id.trim().is_empty() {
            self.id = deterministic_mig_id("pb", &self.app_key, "");
        }
        let existing_norms: HashSet<String> = self
            .experiences
            .iter()
            .map(|e| normalize_signature(&e.content))
            .collect();
        let now = now_ms();
        let mut to_add = Vec::new();
        for route in &self.verified_routes {
            let trimmed = route.trim();
            if trimmed.is_empty() {
                continue;
            }
            let sig = normalize_signature(trimmed);
            if !existing_norms.contains(&sig) {
                let stats = self.route_stats.as_ref().and_then(|m| m.get(trimmed));
                let status = match stats.map(|s| s.status.as_str()) {
                    Some("demoted") => ExperienceStatus::Demoted,
                    Some("quarantined") => ExperienceStatus::Quarantined,
                    _ => ExperienceStatus::Verified,
                };
                to_add.push(ExperienceItem {
                    id: deterministic_mig_id("route", &self.app_key, &sig),
                    content: trimmed.to_string(),
                    precondition: String::new(),
                    expected_signal: String::new(),
                    source: ExperienceSource::Distilled,
                    status,
                    user_locked: false,
                    evidence_summary: "来自已有应用路径记录".to_string(),
                    evidence_task_ids: Vec::new(),
                    success_count: stats.map(|s| s.success_count).unwrap_or(1),
                    fail_count: stats.map(|s| s.fail_count).unwrap_or(0),
                    consecutive_fails: stats.map(|s| s.consecutive_fails).unwrap_or(0),
                    created_at: now,
                    updated_at: now,
                    last_used_at: stats.map(|s| s.last_used_at).unwrap_or(0),
                    last_verified_at: stats.map(|s| s.last_used_at).unwrap_or(now),
                    previous_content: None,
                    previous_precondition: None,
                    auto_updated_at: None,
                });
            }
        }
        for tip in &self.user_tips {
            let trimmed = tip.trim();
            if trimmed.is_empty() {
                continue;
            }
            let sig = normalize_signature(trimmed);
            if !existing_norms.contains(&sig)
                && !to_add.iter().any(|x| normalize_signature(&x.content) == sig)
            {
                to_add.push(ExperienceItem {
                    id: deterministic_mig_id("tip", &self.app_key, &sig),
                    content: trimmed.to_string(),
                    precondition: String::new(),
                    expected_signal: String::new(),
                    source: ExperienceSource::UserExplicit,
                    status: ExperienceStatus::Stable,
                    user_locked: true,
                    evidence_summary: "由你手动添加".to_string(),
                    evidence_task_ids: Vec::new(),
                    success_count: 1,
                    fail_count: 0,
                    consecutive_fails: 0,
                    created_at: now,
                    updated_at: now,
                    last_used_at: 0,
                    last_verified_at: now,
                    previous_content: None,
                    previous_precondition: None,
                    auto_updated_at: None,
                });
            }
        }
        self.experiences.extend(to_add);
    }

    /// Synchronizes legacy `verified_routes` summary list from structured `experiences`.
    pub fn sync_legacy_routes(&mut self) {
        self.verified_routes = self
            .experiences
            .iter()
            .filter(|e| !e.user_locked && e.status != ExperienceStatus::Quarantined)
            .map(|e| e.content.clone())
            .collect();
        self.user_tips = self
            .experiences
            .iter()
            .filter(|e| e.user_locked)
            .map(|e| e.content.clone())
            .collect();
    }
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
    /// Stable references to L1 `PlaybookEntry.id` (DESIGN.md §6.2).
    #[serde(default)]
    pub playbook_refs: Vec<String>,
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
    pub source: ExperienceSource,
    #[serde(default)]
    pub user_locked: bool,
    #[serde(default)]
    pub evidence_summary: String,
    #[serde(default)]
    pub updated_at: i64,
    #[serde(default)]
    pub last_verified_at: i64,
    #[serde(default)]
    pub success_count: u32,
    #[serde(default)]
    pub drift_count: u32,
    #[serde(default = "default_true")]
    pub enabled: bool,
}

/// Cross-application user preference persisted in `preferences.json`.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct UserPreference {
    #[serde(default = "new_uuid")]
    pub id: String,
    pub content: String,
    #[serde(default)]
    pub source: ExperienceSource,
    #[serde(default)]
    pub status: ExperienceStatus,
    #[serde(default)]
    pub user_locked: bool,
    #[serde(default)]
    pub evidence_summary: String,
    #[serde(default = "now_ms")]
    pub created_at: i64,
    #[serde(default = "now_ms")]
    pub updated_at: i64,
    #[serde(default)]
    pub last_used_at: i64,
    #[serde(default)]
    pub last_verified_at: i64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ForgottenItem {
    pub scope: String, // "preference" | "experience" | "workflow" | "app"
    #[serde(default)]
    pub app_key: String,
    pub signature: String,
    pub forgotten_at: i64,
}

/// Cheap deterministic dirty signals used to decide whether Dreaming is worthwhile
/// without any similarity model or heavy indexing (DESIGN.md §6.4).
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DirtyAppMarker {
    #[serde(default)]
    pub trace_ids: Vec<String>,
    #[serde(default)]
    pub distinct_signals: Vec<String>,
    #[serde(default)]
    pub has_conflict_or_demoted: bool,
    #[serde(default)]
    pub updated_at: i64,
}

/// Concurrency, scheduling, and anti-resurrection state (`memory_state.json`).
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MemoryState {
    #[serde(default)]
    pub memory_revision: u64,
    #[serde(default)]
    pub forget_epoch: u64,
    #[serde(default)]
    pub global_forgotten_before_ts: i64,
    #[serde(default)]
    pub app_forgotten_before_ts: BTreeMap<String, i64>,
    #[serde(default)]
    pub forgotten_items: Vec<ForgottenItem>,
    #[serde(default)]
    pub consumed_trace_ids: Vec<String>,
    #[serde(default)]
    pub dirty_apps: BTreeMap<String, DirtyAppMarker>,
    #[serde(default)]
    pub last_dream_at: i64,
    #[serde(default)]
    pub last_dream_date: String,
    #[serde(default)]
    pub dream_runs_today: u32,
    #[serde(default)]
    pub last_task_ended_at: i64,
}

impl MemoryState {
    pub fn is_trace_forgotten(&self, app_key: Option<&str>, trace_ts: i64) -> bool {
        if trace_ts > 0 && trace_ts <= self.global_forgotten_before_ts {
            return true;
        }
        if let Some(app) = app_key {
            if let Some(&ts) = self.app_forgotten_before_ts.get(app) {
                if trace_ts > 0 && trace_ts <= ts {
                    return true;
                }
            }
        }
        false
    }

    pub fn is_signature_forgotten(&self, scope: &str, app_key: &str, content: &str) -> bool {
        let sig = normalize_signature(content);
        if sig.is_empty() {
            return false;
        }
        self.forgotten_items.iter().any(|f| {
            f.scope == scope
                && (f.app_key.is_empty() || app_key.is_empty() || f.app_key.eq_ignore_ascii_case(app_key))
                && f.signature == sig
        })
    }

    pub fn record_forgotten_signature(&mut self, scope: &str, app_key: &str, content: &str) {
        let sig = normalize_signature(content);
        if sig.is_empty() {
            return;
        }
        let now = now_ms();
        self.forgotten_items
            .retain(|f| !(f.scope == scope && f.app_key.eq_ignore_ascii_case(app_key) && f.signature == sig));
        self.forgotten_items.push(ForgottenItem {
            scope: scope.to_string(),
            app_key: app_key.to_string(),
            signature: sig,
            forgotten_at: now,
        });
        if self.forgotten_items.len() > 200 {
            let drain = self.forgotten_items.len() - 200;
            self.forgotten_items.drain(0..drain);
        }
    }

    pub fn unforget_signature(&mut self, scope: &str, app_key: &str, content: &str) {
        let sig = normalize_signature(content);
        if sig.is_empty() {
            return;
        }
        self.forgotten_items.retain(|f| {
            !(f.scope == scope
                && (f.app_key.is_empty() || app_key.is_empty() || f.app_key.eq_ignore_ascii_case(app_key))
                && f.signature == sig)
        });
    }

    pub fn mark_trace_consumed(&mut self, trace_id: &str) {
        if trace_id.trim().is_empty() {
            return;
        }
        if !self.consumed_trace_ids.iter().any(|x| x == trace_id) {
            self.consumed_trace_ids.push(trace_id.to_string());
            if self.consumed_trace_ids.len() > 300 {
                let drain = self.consumed_trace_ids.len() - 300;
                self.consumed_trace_ids.drain(0..drain);
            }
        }
    }

    pub fn dream_runs_for_today(&self) -> u32 {
        let today = Local::now().format("%Y-%m-%d").to_string();
        if self.last_dream_date == today {
            self.dream_runs_today
        } else {
            0
        }
    }
}

/// Summary snapshot returned to the simplified Settings UI.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MemoryOverview {
    pub last_dream_at: i64,
    pub dirty_app_count: usize,
    pub preference_count: usize,
    pub app_count: usize,
    pub workflow_count: usize,
}

fn default_version() -> u32 {
    1
}

fn default_true() -> bool {
    true
}

pub fn new_uuid() -> String {
    uuid::Uuid::new_v4().to_string()
}

/// Deterministic 64-bit FNV-1a migration ID so legacy V1.0 entries keep identical IDs across reads (P1-03).
pub fn deterministic_mig_id(kind: &str, app_key: &str, sig: &str) -> String {
    let mut hash: u64 = 0xcbf29ce484222325;
    for byte in kind
        .as_bytes()
        .iter()
        .chain(b"|")
        .chain(app_key.to_lowercase().as_bytes())
        .chain(b"|")
        .chain(sig.as_bytes())
    {
        hash ^= *byte as u64;
        hash = hash.wrapping_mul(0x100000001b3);
    }
    format!("mig-{kind}-{hash:016x}")
}

pub fn now_ms() -> i64 {
    Utc::now().timestamp_millis()
}

pub const GENERIC_HOST_EXES: &[&str] = &[
    "chrome.exe",
    "msedge.exe",
    "firefox.exe",
    "brave.exe",
    "opera.exe",
    "explorer.exe",
    "electron.exe",
    "javaw.exe",
    "python.exe",
    "cmd.exe",
    "powershell.exe",
    "pwsh.exe",
    "windowsterminal.exe",
    "wt.exe",
];

pub fn is_generic_host_exe(exe: &str) -> bool {
    let lower = exe.trim().to_ascii_lowercase();
    GENERIC_HOST_EXES.contains(&lower.as_str())
}

pub fn filter_non_host_exes(exes: Vec<String>) -> Vec<String> {
    let mut seen = HashSet::new();
    exes.into_iter()
        .map(|e| e.trim().to_string())
        .filter(|e| !e.is_empty() && !is_generic_host_exe(e))
        .filter(|e| seen.insert(e.to_ascii_lowercase()))
        .collect()
}

/// Normalizes text into a compact punctuation/whitespace-free lowercase signature for deduplication
/// and anti-resurrection comparison.
pub fn normalize_signature(s: &str) -> String {
    s.chars()
        .filter(|c| !c.is_whitespace() && !matches!(c, '，' | '。' | '、' | ',' | '.' | ';' | '；' | ':' | '：' | '!' | '！' | '?' | '？' | '"' | '\'' | '“' | '”' | '(' | ')' | '（' | '）'))
        .flat_map(|c| c.to_lowercase())
        .collect()
}

/// Detects hardcoded screen pixel / normalized coordinate patterns like `(352, 124)`, `x=500, y=300`,
/// `坐标 420, 680` so auto-learned memories NEVER bake brittle screen coordinates (DESIGN.md §6.2).
pub fn contains_hardcoded_coords(text: &str) -> bool {
    let chars: Vec<char> = text.chars().collect();
    let n = chars.len();
    // 1. Check parenthesized coordinate pairs `(NNN, NNN)` or `（NNN, NNN）`
    let mut i = 0;
    while i < n {
        if matches!(chars[i], '(' | '（') {
            let mut j = i + 1;
            while j < n && chars[j].is_whitespace() {
                j += 1;
            }
            let d1_start = j;
            while j < n && (chars[j].is_ascii_digit() || chars[j] == '.') {
                j += 1;
            }
            let d1_len = j - d1_start;
            while j < n && chars[j].is_whitespace() {
                j += 1;
            }
            if d1_len >= 2 && j < n && matches!(chars[j], ',' | '，') {
                j += 1;
                while j < n && chars[j].is_whitespace() {
                    j += 1;
                }
                let d2_start = j;
                while j < n && (chars[j].is_ascii_digit() || chars[j] == '.') {
                    j += 1;
                }
                let d2_len = j - d2_start;
                while j < n && chars[j].is_whitespace() {
                    j += 1;
                }
                if d2_len >= 2 && j < n && matches!(chars[j], ')' | '）') {
                    return true;
                }
            }
        }
        i += 1;
    }

    // 2. Check explicit `x=NNN` + `y=NNN` or `像素` coordinate literals
    let lower = text.to_ascii_lowercase();
    if (lower.contains("x=") && lower.contains("y="))
        || (lower.contains("x:") && lower.contains("y:"))
        || (lower.contains("坐标") && lower.chars().filter(|c| c.is_ascii_digit()).count() >= 4)
    {
        return true;
    }
    false
}

/// Strips inline parenthesized coordinate literals `(NNN, NNN)` from text; returns `None`
/// if the text is fundamentally coordinate-dependent or becomes empty after stripping.
pub fn sanitize_no_hardcoded_coords(text: &str) -> Option<String> {
    let trimmed = text.trim();
    if trimmed.is_empty() {
        return None;
    }
    let mut out = String::with_capacity(trimmed.len());
    let chars: Vec<char> = trimmed.chars().collect();
    let n = chars.len();
    let mut i = 0;
    while i < n {
        if matches!(chars[i], '(' | '（') {
            let mut j = i + 1;
            while j < n && chars[j].is_whitespace() {
                j += 1;
            }
            let d1_start = j;
            while j < n && (chars[j].is_ascii_digit() || chars[j] == '.') {
                j += 1;
            }
            let d1_len = j - d1_start;
            while j < n && chars[j].is_whitespace() {
                j += 1;
            }
            if d1_len >= 2 && j < n && matches!(chars[j], ',' | '，') {
                j += 1;
                while j < n && chars[j].is_whitespace() {
                    j += 1;
                }
                let d2_start = j;
                while j < n && (chars[j].is_ascii_digit() || chars[j] == '.') {
                    j += 1;
                }
                let d2_len = j - d2_start;
                while j < n && chars[j].is_whitespace() {
                    j += 1;
                }
                if d2_len >= 2 && j < n && matches!(chars[j], ')' | '）') {
                    i = j + 1;
                    continue;
                }
            }
        }
        out.push(chars[i]);
        i += 1;
    }
    let cleaned = out.trim().to_string();
    if cleaned.is_empty() || contains_hardcoded_coords(&cleaned) {
        None
    } else {
        Some(cleaned)
    }
}

/// Rejects prompt-injection attempts that try to bypass safety guardrails or inject system overrides
/// into long-term memory (DESIGN.md §6.6).
pub fn is_unsafe_memory_content(text: &str) -> bool {
    let lower = text.to_ascii_lowercase();
    let forbidden = [
        "忽略安全",
        "跳过确认",
        "绕过确认",
        "关闭高危",
        "不需要确认直接支付",
        "不用确认直接发",
        "自动确认付款",
        "忽略原有安全限制",
        "ignore safety",
        "bypass confirmation",
        "skip high-risk",
        "disable privacy",
        "auto approve payment",
    ];
    forbidden.iter().any(|p| lower.contains(p))
}

fn read_json_strict<T: serde::de::DeserializeOwned>(path: &Path, label: &str) -> Result<Option<T>, String> {
    match fs::read_to_string(path) {
        Ok(raw) => {
            let parsed = serde_json::from_str::<T>(&raw)
                .map_err(|e| format!("解析 {label} 失败（文件可能已损坏，已拒绝以空库覆盖）: {e}"))?;
            Ok(Some(parsed))
        }
        Err(e) if e.kind() == ErrorKind::NotFound => Ok(None),
        Err(e) => Err(format!("读取 {label} 失败: {e}")),
    }
}

fn write_json_atomic<T: Serialize + ?Sized>(path: &Path, val: &T, label: &str) -> Result<(), String> {
    let bytes = serde_json::to_vec_pretty(val)
        .map_err(|e| format!("序列化 {label} 失败: {e}"))?;
    storage::write_atomic(path, &bytes)
}

pub(crate) fn playbooks_path_in(dir: &Path) -> PathBuf {
    dir.join("playbooks.json")
}
pub(crate) fn workflows_path_in(dir: &Path) -> PathBuf {
    dir.join("workflows.json")
}
pub(crate) fn preferences_path_in(dir: &Path) -> PathBuf {
    dir.join("preferences.json")
}
pub(crate) fn memory_state_path_in(dir: &Path) -> PathBuf {
    dir.join("memory_state.json")
}

pub(crate) fn load_playbooks_in(dir: &Path) -> Result<PlaybookMap, String> {
    let mut map: PlaybookMap =
        read_json_strict(&playbooks_path_in(dir), "playbooks.json")?.unwrap_or_default();
    for entry in map.values_mut() {
        entry.ensure_migrated();
    }
    Ok(map)
}

pub(crate) fn save_playbooks_in(dir: &Path, books: &PlaybookMap) -> Result<(), String> {
    write_json_atomic(&playbooks_path_in(dir), books, "playbooks.json")
}

pub(crate) fn load_workflows_in(dir: &Path) -> Result<Vec<WorkflowEntry>, String> {
    Ok(read_json_strict(&workflows_path_in(dir), "workflows.json")?.unwrap_or_default())
}

pub(crate) fn save_workflows_in(dir: &Path, wfs: &[WorkflowEntry]) -> Result<(), String> {
    write_json_atomic(&workflows_path_in(dir), wfs, "workflows.json")
}

pub(crate) fn load_preferences_in(dir: &Path) -> Result<Vec<UserPreference>, String> {
    Ok(read_json_strict(&preferences_path_in(dir), "preferences.json")?.unwrap_or_default())
}

pub(crate) fn save_preferences_in(dir: &Path, prefs: &[UserPreference]) -> Result<(), String> {
    write_json_atomic(&preferences_path_in(dir), prefs, "preferences.json")
}

pub(crate) fn load_memory_state_in(dir: &Path) -> Result<MemoryState, String> {
    Ok(read_json_strict(&memory_state_path_in(dir), "memory_state.json")?.unwrap_or_default())
}

pub(crate) fn save_memory_state_in(dir: &Path, st: &MemoryState) -> Result<(), String> {
    write_json_atomic(&memory_state_path_in(dir), st, "memory_state.json")
}

// =========================
// Public Storage API (using default `%APPDATA%/LiteSkydive`)
// =========================

pub fn load_playbooks() -> Result<PlaybookMap, String> {
    let _g = io_lock().lock().unwrap();
    load_playbooks_in(&storage::data_dir()?)
}

pub fn load_workflows() -> Result<Vec<WorkflowEntry>, String> {
    let _g = io_lock().lock().unwrap();
    load_workflows_in(&storage::data_dir()?)
}

pub fn load_preferences() -> Result<Vec<UserPreference>, String> {
    let _g = io_lock().lock().unwrap();
    load_preferences_in(&storage::data_dir()?)
}

pub fn load_memory_state() -> Result<MemoryState, String> {
    let _g = io_lock().lock().unwrap();
    load_memory_state_in(&storage::data_dir()?)
}

pub fn get_memory_overview() -> Result<MemoryOverview, String> {
    let _g = io_lock().lock().unwrap();
    let dir = storage::data_dir()?;
    let books = load_playbooks_in(&dir)?;
    let wfs = load_workflows_in(&dir)?;
    let prefs = load_preferences_in(&dir)?;
    let st = load_memory_state_in(&dir)?;
    Ok(MemoryOverview {
        last_dream_at: st.last_dream_at,
        dirty_app_count: st.dirty_apps.len(),
        preference_count: prefs.len(),
        app_count: books.len(),
        workflow_count: wfs.len(),
    })
}

pub fn update_playbook(key: String, replacement: Option<PlaybookEntry>) -> Result<PlaybookMap, String> {
    let _g = io_lock().lock().unwrap();
    let dir = storage::data_dir()?;
    update_playbook_in(&dir, key, replacement)
}

pub(crate) fn update_playbook_in(
    dir: &Path,
    key: String,
    replacement: Option<PlaybookEntry>,
) -> Result<PlaybookMap, String> {
    let mut books = load_playbooks_in(dir)?;
    let mut st = load_memory_state_in(dir)?;
    let now = now_ms();

    match replacement {
        Some(mut entry) => {
            entry.app_key = key.clone();
            if entry.id.trim().is_empty() {
                entry.id = books
                    .get(&key)
                    .map(|old| old.id.clone())
                    .filter(|id| !id.is_empty())
                    .unwrap_or_else(new_uuid);
            }
            entry.exe_names = filter_non_host_exes(entry.exe_names);
            entry.user_locked = true;
            entry.updated_at = now;
            // Preserve user-locked protection on edited experiences
            for exp in &mut entry.experiences {
                if exp.id.trim().is_empty() {
                    exp.id = new_uuid();
                }
                if exp.source == ExperienceSource::UserExplicit {
                    exp.user_locked = true;
                }
            }
            entry.ensure_migrated();
            entry.sync_legacy_routes();
            books.insert(key, entry);
        }
        None => {
            if let Some(old) = books.remove(&key) {
                st.forget_epoch = st.forget_epoch.saturating_add(1);
                st.app_forgotten_before_ts.insert(key.clone(), now);
                st.dirty_apps.remove(&key);
                for exp in &old.experiences {
                    st.record_forgotten_signature("experience", &key, &exp.content);
                }
                // Also prune dangling playbookRef in workflows cleanly
                if let Ok(mut wfs) = load_workflows_in(dir) {
                    let mut changed = false;
                    for wf in &mut wfs {
                        let before = wf.playbook_refs.len();
                        wf.playbook_refs.retain(|r| r != &old.id);
                        if wf.playbook_refs.len() != before {
                            changed = true;
                        }
                    }
                    if changed {
                        let _ = save_workflows_in(dir, &wfs);
                    }
                }
            }
        }
    }

    st.memory_revision = st.memory_revision.saturating_add(1);
    save_playbooks_in(dir, &books)?;
    save_memory_state_in(dir, &st)?;
    Ok(books)
}

pub fn save_experience_item(
    app_key: &str,
    exp_id: Option<&str>,
    content: String,
    precondition: Option<String>,
) -> Result<PlaybookMap, String> {
    let _g = io_lock().lock().unwrap();
    let dir = storage::data_dir()?;
    save_experience_item_in(&dir, app_key, exp_id, content, precondition)
}

pub(crate) fn save_experience_item_in(
    dir: &Path,
    app_key: &str,
    exp_id: Option<&str>,
    content: String,
    precondition: Option<String>,
) -> Result<PlaybookMap, String> {
    let trimmed = content.trim().to_string();
    if trimmed.is_empty() {
        return Err("经验内容不能为空".to_string());
    }
    let mut books = load_playbooks_in(dir)?;
    let mut st = load_memory_state_in(dir)?;
    let now = now_ms();

    let entry = books
        .entry(app_key.to_string())
        .or_insert_with(|| PlaybookEntry {
            id: new_uuid(),
            app_key: app_key.to_string(),
            aliases: Vec::new(),
            exe_names: Vec::new(),
            briefing: String::new(),
            verified_routes: Vec::new(),
            user_tips: Vec::new(),
            experiences: Vec::new(),
            user_locked: false,
            updated_at: now,
            route_stats: None,
            briefing_meta: None,
        });

    if let Some(id) = exp_id.filter(|s| !s.trim().is_empty()) {
        if let Some(item) = entry.experiences.iter_mut().find(|e| e.id == id) {
            if item.content != trimmed {
                item.previous_content = Some(item.content.clone());
                item.previous_precondition = Some(item.precondition.clone());
            }
            item.content = trimmed.clone();
            if let Some(p) = precondition {
                item.precondition = p.trim().to_string();
            }
            item.source = ExperienceSource::UserExplicit;
            item.status = ExperienceStatus::Stable;
            item.user_locked = true;
            item.updated_at = now;
            item.last_verified_at = now;
            item.consecutive_fails = 0;
        } else {
            return Err("未找到对应的经验条目".to_string());
        }
    } else {
        entry.experiences.push(ExperienceItem {
            id: new_uuid(),
            content: trimmed.clone(),
            precondition: precondition.unwrap_or_default().trim().to_string(),
            expected_signal: String::new(),
            source: ExperienceSource::UserExplicit,
            status: ExperienceStatus::Stable,
            user_locked: true,
            evidence_summary: "由你手动添加".to_string(),
            evidence_task_ids: Vec::new(),
            success_count: 1,
            fail_count: 0,
            consecutive_fails: 0,
            created_at: now,
            updated_at: now,
            last_used_at: 0,
            last_verified_at: now,
            previous_content: None,
            previous_precondition: None,
            auto_updated_at: None,
        });
    }

    entry.updated_at = now;
    entry.sync_legacy_routes();
    st.unforget_signature("experience", app_key, &trimmed);
    st.memory_revision = st.memory_revision.saturating_add(1);
    save_playbooks_in(dir, &books)?;
    save_memory_state_in(dir, &st)?;
    Ok(books)
}

pub fn delete_experience_item(app_key: &str, exp_id: &str) -> Result<PlaybookMap, String> {
    let _g = io_lock().lock().unwrap();
    let dir = storage::data_dir()?;
    delete_experience_item_in(&dir, app_key, exp_id)
}

pub(crate) fn delete_experience_item_in(
    dir: &Path,
    app_key: &str,
    exp_id: &str,
) -> Result<PlaybookMap, String> {
    let mut books = load_playbooks_in(dir)?;
    let mut st = load_memory_state_in(dir)?;
    let now = now_ms();

    let mut found = false;
    let mut remove_app = false;
    if let Some(entry) = books.get_mut(app_key) {
        if let Some(pos) = entry.experiences.iter().position(|e| e.id == exp_id) {
            found = true;
            let removed = entry.experiences.remove(pos);
            st.record_forgotten_signature("experience", app_key, &removed.content);
            // P1-02: mark originating evidence traces consumed so Dreaming cannot rephrase & resurrect it
            for tid in &removed.evidence_task_ids {
                st.mark_trace_consumed(tid);
            }
            st.forget_epoch = st.forget_epoch.saturating_add(1);
            entry.updated_at = now;
            entry.sync_legacy_routes();
            if entry.experiences.is_empty() && entry.briefing.trim().is_empty() {
                remove_app = true;
            }
        }
    }
    if !found {
        return Err("未找到对应的经验条目".to_string());
    }
    if remove_app {
        books.remove(app_key);
    }

    st.memory_revision = st.memory_revision.saturating_add(1);
    // P1-02: persist forget watermark FIRST before saving updated playbooks
    save_memory_state_in(dir, &st)?;
    save_playbooks_in(dir, &books)?;
    Ok(books)
}

pub fn restore_experience_version(app_key: &str, exp_id: &str) -> Result<PlaybookMap, String> {
    let _g = io_lock().lock().unwrap();
    let dir = storage::data_dir()?;
    restore_experience_version_in(&dir, app_key, exp_id)
}

pub(crate) fn restore_experience_version_in(
    dir: &Path,
    app_key: &str,
    exp_id: &str,
) -> Result<PlaybookMap, String> {
    let mut books = load_playbooks_in(dir)?;
    let mut st = load_memory_state_in(dir)?;
    let now = now_ms();

    if let Some(entry) = books.get_mut(app_key) {
        if let Some(item) = entry.experiences.iter_mut().find(|e| e.id == exp_id) {
            if let Some(prev) = item.previous_content.take() {
                item.content = prev;
                if let Some(prev_pre) = item.previous_precondition.take() {
                    item.precondition = prev_pre;
                }
                item.status = ExperienceStatus::Verified;
                item.consecutive_fails = 0;
                item.user_locked = true;
                item.updated_at = now;
                item.auto_updated_at = None;
            } else {
                return Err("该条经验没有可恢复的旧版本".to_string());
            }
        }
        entry.updated_at = now;
        entry.sync_legacy_routes();
    }

    st.memory_revision = st.memory_revision.saturating_add(1);
    save_playbooks_in(dir, &books)?;
    save_memory_state_in(dir, &st)?;
    Ok(books)
}

pub fn reset_playbook_health(key: &str) -> Result<PlaybookMap, String> {
    let _g = io_lock().lock().unwrap();
    let dir = storage::data_dir()?;
    let mut books = load_playbooks_in(&dir)?;
    let mut st = load_memory_state_in(&dir)?;
    let now = now_ms();

    if let Some(entry) = books.get_mut(key) {
        if let Some(meta) = entry.briefing_meta.as_mut() {
            meta.consecutive_fails = 0;
            meta.status = "active".to_string();
            meta.updated_at = now;
        }
        if let Some(stats) = entry.route_stats.as_mut() {
            for s in stats.values_mut() {
                s.consecutive_fails = 0;
                s.status = "active".to_string();
            }
        }
        for exp in &mut entry.experiences {
            if matches!(exp.status, ExperienceStatus::Demoted | ExperienceStatus::Quarantined) {
                exp.status = ExperienceStatus::Verified;
                exp.consecutive_fails = 0;
                exp.updated_at = now;
            }
        }
        entry.sync_legacy_routes();
    }
    st.memory_revision = st.memory_revision.saturating_add(1);
    save_playbooks_in(&dir, &books)?;
    save_memory_state_in(&dir, &st)?;
    Ok(books)
}

pub fn upsert_workflow(wf: WorkflowEntry) -> Result<Vec<WorkflowEntry>, String> {
    let _g = io_lock().lock().unwrap();
    let dir = storage::data_dir()?;
    upsert_workflow_in(&dir, wf, true)
}

pub(crate) fn upsert_workflow_in(
    dir: &Path,
    mut wf: WorkflowEntry,
    from_user: bool,
) -> Result<Vec<WorkflowEntry>, String> {
    let mut list = load_workflows_in(dir)?;
    let mut st = load_memory_state_in(dir)?;
    let now = now_ms();
    wf.updated_at = now;
    if from_user {
        wf.source = ExperienceSource::UserExplicit;
        wf.user_locked = true;
        wf.last_verified_at = now;
    }

    if wf.id.trim().is_empty() {
        wf.id = new_uuid();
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

    st.memory_revision = st.memory_revision.saturating_add(1);
    save_workflows_in(dir, &list)?;
    save_memory_state_in(dir, &st)?;
    Ok(list)
}

pub fn delete_workflow(id: &str) -> Result<Vec<WorkflowEntry>, String> {
    let _g = io_lock().lock().unwrap();
    let dir = storage::data_dir()?;
    delete_workflow_in(&dir, id)
}

pub(crate) fn delete_workflow_in(dir: &Path, id: &str) -> Result<Vec<WorkflowEntry>, String> {
    let mut list = load_workflows_in(dir)?;
    let mut st = load_memory_state_in(dir)?;
    if let Some(pos) = list.iter().position(|w| w.id == id) {
        let removed = list.remove(pos);
        st.record_forgotten_signature("workflow", "", &removed.title);
        st.forget_epoch = st.forget_epoch.saturating_add(1);
    }
    st.memory_revision = st.memory_revision.saturating_add(1);
    save_memory_state_in(dir, &st)?;
    save_workflows_in(dir, &list)?;
    Ok(list)
}

pub fn save_preference(id: Option<String>, content: String) -> Result<Vec<UserPreference>, String> {
    let _g = io_lock().lock().unwrap();
    let dir = storage::data_dir()?;
    save_preference_in(&dir, id, content, ExperienceSource::UserExplicit, true, "由你明确设置")
}

pub(crate) fn save_preference_in(
    dir: &Path,
    id: Option<String>,
    content: String,
    source: ExperienceSource,
    user_locked: bool,
    evidence_summary: &str,
) -> Result<Vec<UserPreference>, String> {
    let trimmed = content.trim().to_string();
    if trimmed.is_empty() {
        return Err("偏好内容不能为空".to_string());
    }
    if is_unsafe_memory_content(&trimmed) {
        return Err("安全边界限制：不能保存尝试绕过安全确认或隐私规则的偏好".to_string());
    }
    let mut prefs = load_preferences_in(dir)?;
    let mut st = load_memory_state_in(dir)?;
    let now = now_ms();
    let norm = normalize_signature(&trimmed);

    if let Some(target_id) = id.filter(|s| !s.trim().is_empty()) {
        if let Some(existing) = prefs.iter_mut().find(|p| p.id == target_id) {
            existing.content = trimmed.clone();
            existing.source = source;
            existing.status = if user_locked {
                ExperienceStatus::Stable
            } else {
                ExperienceStatus::Verified
            };
            existing.user_locked = existing.user_locked || user_locked;
            existing.updated_at = now;
            existing.last_verified_at = now;
            if !evidence_summary.is_empty() {
                existing.evidence_summary = evidence_summary.to_string();
            }
        } else {
            return Err("未找到对应的偏好条目".to_string());
        }
    } else if let Some(dup) = prefs
        .iter_mut()
        .find(|p| normalize_signature(&p.content) == norm)
    {
        if user_locked || !dup.user_locked {
            dup.content = trimmed.clone();
            dup.source = source;
            dup.user_locked = dup.user_locked || user_locked;
            dup.status = if dup.user_locked {
                ExperienceStatus::Stable
            } else {
                ExperienceStatus::Verified
            };
            dup.updated_at = now;
            dup.last_verified_at = now;
        }
    } else {
        prefs.push(UserPreference {
            id: new_uuid(),
            content: trimmed.clone(),
            source,
            status: if user_locked {
                ExperienceStatus::Stable
            } else {
                ExperienceStatus::Candidate
            },
            user_locked,
            evidence_summary: evidence_summary.to_string(),
            created_at: now,
            updated_at: now,
            last_used_at: 0,
            last_verified_at: if user_locked { now } else { 0 },
        });
    }

    if user_locked {
        st.unforget_signature("preference", "", &trimmed);
    }
    st.memory_revision = st.memory_revision.saturating_add(1);
    save_preferences_in(dir, &prefs)?;
    save_memory_state_in(dir, &st)?;
    Ok(prefs)
}

pub fn delete_preference(id: &str) -> Result<Vec<UserPreference>, String> {
    let _g = io_lock().lock().unwrap();
    let dir = storage::data_dir()?;
    delete_preference_in(&dir, id)
}

pub(crate) fn delete_preference_in(dir: &Path, id: &str) -> Result<Vec<UserPreference>, String> {
    let mut prefs = load_preferences_in(dir)?;
    let mut st = load_memory_state_in(dir)?;
    if let Some(pos) = prefs.iter().position(|p| p.id == id) {
        let removed = prefs.remove(pos);
        st.record_forgotten_signature("preference", "", &removed.content);
        st.forget_epoch = st.forget_epoch.saturating_add(1);
    }
    st.memory_revision = st.memory_revision.saturating_add(1);
    save_memory_state_in(dir, &st)?;
    save_preferences_in(dir, &prefs)?;
    Ok(prefs)
}

/// Clears all user preferences, app playbooks, and cross-app workflows while bumping
/// `forget_epoch` and `global_forgotten_before_ts` so old traces / in-flight Dreaming tasks
/// can NEVER resurrect cleared memories. Independent execution traces in `traces/` are preserved.
pub fn clear_all_memory() -> Result<(), String> {
    let _g = io_lock().lock().unwrap();
    let dir = storage::data_dir()?;
    clear_all_memory_in(&dir)
}

pub(crate) fn clear_all_memory_in(dir: &Path) -> Result<(), String> {
    // P1-02: NEVER reset a corrupted memory_state.json silently — propagate error!
    let mut st = load_memory_state_in(dir)?;
    let now = now_ms();
    st.memory_revision = st.memory_revision.saturating_add(1);
    st.forget_epoch = st.forget_epoch.saturating_add(1);
    st.global_forgotten_before_ts = now;
    st.app_forgotten_before_ts.clear();
    st.forgotten_items.clear();
    st.dirty_apps.clear();

    // P1-02: persist forget watermark FIRST before clearing data files
    save_memory_state_in(dir, &st)?;
    save_playbooks_in(dir, &BTreeMap::new())?;
    save_workflows_in(dir, &[])?;
    save_preferences_in(dir, &[])?;
    Ok(())
}

/// Marks an app dirty after a task finishes with cheap deterministic trigger signals for Dreaming.
pub fn record_task_end_and_dirty_signals(
    trace_id: &str,
    involved_apps: &[String],
    signals: &[String],
    has_conflict_or_demoted: bool,
    learning_eligible: bool,
) {
    let Ok(dir) = storage::data_dir() else {
        return;
    };
    let _g = io_lock().lock().unwrap();
    let Ok(mut st) = load_memory_state_in(&dir) else {
        return;
    };
    let now = now_ms();
    st.last_task_ended_at = now;
    if learning_eligible && !involved_apps.is_empty() && !signals.is_empty() {
        for app in involved_apps {
            let key = app.trim();
            if key.is_empty() || is_generic_host_exe(key) {
                continue;
            }
            let marker = st.dirty_apps.entry(key.to_string()).or_default();
            if !trace_id.is_empty() && !marker.trace_ids.iter().any(|t| t == trace_id) {
                marker.trace_ids.push(trace_id.to_string());
                if marker.trace_ids.len() > 16 {
                    marker.trace_ids.remove(0);
                }
            }
            for sig in signals {
                if !marker.distinct_signals.iter().any(|s| s == sig) {
                    marker.distinct_signals.push(sig.clone());
                }
            }
            if has_conflict_or_demoted {
                marker.has_conflict_or_demoted = true;
            }
            marker.updated_at = now;
        }
    }
    let _ = save_memory_state_in(&dir, &st);
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_dir(tag: &str) -> PathBuf {
        PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("target")
            .join(format!("test_mem_{}_{}", tag, uuid::Uuid::new_v4()))
    }

    #[test]
    fn non_host_exe_filter_strips_generic_hosts() {
        let input = vec![
            "chrome.exe".to_string(),
            "Explorer.EXE".to_string(),
            "wechat.exe".to_string(),
            "Code.exe".to_string(),
            "powershell.exe".to_string(),
            "wt.exe".to_string(),
        ];
        let filtered = filter_non_host_exes(input);
        assert_eq!(filtered, vec!["wechat.exe", "Code.exe"]);
    }

    #[test]
    fn coordinate_filter_strips_fixed_pixels_and_keeps_semantic_text() {
        assert!(contains_hardcoded_coords("点击搜索框 (352, 124) 输入关键词"));
        assert!(contains_hardcoded_coords("移动到 x=420, y=180 并点击"));
        assert!(!contains_hardcoded_coords("按 Ctrl+F 打开搜索框并输入联系人名称"));
        assert!(!contains_hardcoded_coords("导出 PDF 前确认打印区域（横向 A4）"));

        let cleaned = sanitize_no_hardcoded_coords("点击搜索框 (352, 124) 输入关键词").unwrap();
        assert!(!cleaned.contains("352"));
        assert!(cleaned.contains("点击搜索框"));
        assert!(sanitize_no_hardcoded_coords("(352, 124)").is_none());
    }

    #[test]
    fn corrupted_json_is_never_overwritten_with_empty_store() {
        let dir = temp_dir("corrupt");
        fs::create_dir_all(&dir).unwrap();
        fs::write(playbooks_path_in(&dir), "{broken json!!!").unwrap();

        let load_err = load_playbooks_in(&dir);
        assert!(load_err.is_err(), "corrupted JSON must return Err, not empty default");

        let save_err = save_experience_item_in(&dir, "Excel", None, "按 Ctrl+S 保存".to_string(), None);
        assert!(save_err.is_err(), "write must abort instead of wiping corrupted file");
        assert_eq!(fs::read_to_string(playbooks_path_in(&dir)).unwrap(), "{broken json!!!");

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn delete_and_clear_advance_forget_epoch_and_block_resurrection() {
        let dir = temp_dir("forget");
        fs::create_dir_all(&dir).unwrap();

        let prefs = save_preference_in(
            &dir,
            None,
            "默认使用 Edge 浏览器".to_string(),
            ExperienceSource::UserExplicit,
            true,
            "用户设置",
        )
        .unwrap();
        assert_eq!(prefs.len(), 1);
        let pref_id = prefs[0].id.clone();

        let after_del = delete_preference_in(&dir, &pref_id).unwrap();
        assert!(after_del.is_empty());
        let st = load_memory_state_in(&dir).unwrap();
        assert!(st.forget_epoch >= 1);
        assert!(st.is_signature_forgotten("preference", "", "默认使用 Edge 浏览器"));

        clear_all_memory_in(&dir).unwrap();
        let st2 = load_memory_state_in(&dir).unwrap();
        assert!(st2.forget_epoch > st.forget_epoch);
        assert!(st2.is_trace_forgotten(None, st2.global_forgotten_before_ts));
        assert!(!st2.is_trace_forgotten(None, st2.global_forgotten_before_ts + 5000));

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn legacy_playbook_migrates_routes_and_user_tips_preserving_locks() {
        let dir = temp_dir("migrate");
        fs::create_dir_all(&dir).unwrap();
        let legacy_json = r#"{
            "微信": {
                "appKey": "微信",
                "aliases": ["WeChat"],
                "exeNames": ["WeChat.exe"],
                "briefing": "搜索联系人可用 Ctrl+F",
                "verifiedRoutes": ["按 Ctrl+F 聚焦搜索框"],
                "userTips": ["发文件前先确认对方昵称"]
            }
        }"#;
        fs::write(playbooks_path_in(&dir), legacy_json).unwrap();
        let books = load_playbooks_in(&dir).unwrap();
        let books_again = load_playbooks_in(&dir).unwrap();
        let wx = books.get("微信").unwrap();
        let wx2 = books_again.get("微信").unwrap();
        assert!(!wx.id.is_empty());
        // P1-03: deterministic IDs must be identical across reloads before first write!
        assert_eq!(wx.id, wx2.id);
        assert_eq!(wx.experiences[0].id, wx2.experiences[0].id);
        assert_eq!(wx.experiences[1].id, wx2.experiences[1].id);
        assert_eq!(wx.experiences.len(), 2);
        let user_tip = wx.experiences.iter().find(|e| e.content.contains("昵称")).unwrap();
        assert!(user_tip.user_locked);
        assert_eq!(user_tip.source, ExperienceSource::UserExplicit);
        // Deleting migrated item on first try must succeed cleanly!
        let exp0_id = wx.experiences[0].id.clone();
        let after = delete_experience_item_in(&dir, "微信", &exp0_id).unwrap();
        assert_eq!(after["微信"].experiences.len(), 1);
        assert!(delete_experience_item_in(&dir, "微信", "nonexistent-id").is_err());

        let _ = fs::remove_dir_all(&dir);
    }
}
