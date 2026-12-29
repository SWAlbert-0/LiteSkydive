use serde::{Deserialize, Serialize};
use std::collections::HashSet;
use std::fs;
use std::path::Path;

use crate::memory::{is_generic_host_exe, now_ms};
use crate::model::Action;
use crate::telemetry::{MemoryUsageRecord, TraceMeta, TraceStepRecord};

/// Allow-listed, privacy-sanitized execution view passed to Learner & Dreaming models.
/// Raw `TypeText` payloads, local paths, emails, secrets, and raw window titles are scrubbed
/// before ever leaving the process (DESIGN.md §6.6).
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct LearningTrace {
    pub task_id: String,
    pub finished_at: i64,
    pub sanitized_goal: String,
    pub involved_apps: Vec<String>,
    pub sanitized_steers: Vec<String>,
    pub actions: Vec<SanitizedStep>,
    pub memory_usage: Vec<MemoryUsageRecord>,
    pub stagnation_events: u32,
    pub session_bypassed_ids: Vec<String>,
    pub bypass_succeeded: bool,
    pub final_outcome: String,
    pub sanitized_summary: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SanitizedStep {
    pub step: u32,
    pub app: String,
    pub action_kind: String,
    pub action_summary: String,
    pub reason: String,
    pub guard_verdict: String,
    pub receipt_code: String,
    pub screen_changed: bool,
}

/// Scrubs potentially sensitive strings (API keys, emails, file paths, long numeric IDs/phones)
/// while preserving semantic intent for Learner / Dreaming.
pub fn sanitize_free_text(raw: &str, max_chars: usize) -> String {
    let mut out = String::with_capacity(raw.len().min(max_chars + 16));
    for token in raw.split_whitespace() {
        if !out.is_empty() {
            out.push(' ');
        }
        let lower = token.to_ascii_lowercase();
        let is_secret = lower.starts_with("sk-")
            || lower.starts_with("ghp_")
            || lower.starts_with("bearer")
            || lower.contains("password=")
            || lower.contains("token=")
            || lower.contains("apikey=");
        let is_email = token.contains('@') && token.contains('.') && token.len() >= 6;
        let is_win_path = token.len() >= 4
            && token.as_bytes().get(1) == Some(&b':')
            && (token.as_bytes().get(2) == Some(&b'\\') || token.as_bytes().get(2) == Some(&b'/'));
        let digit_count = token.chars().filter(|c| c.is_ascii_digit()).count();
        let is_long_digits = digit_count >= 8 && digit_count * 2 >= token.len();

        if is_secret {
            out.push_str("<redacted_secret>");
        } else if is_email {
            out.push_str("<email>");
        } else if is_win_path {
            // Preserve only drive root hint like `D:\...` (useful for preferences like "保存到 D 盘")
            let drive = token.chars().next().unwrap_or('C').to_ascii_uppercase();
            out.push_str(&format!("{drive}:\\<path>"));
        } else if is_long_digits {
            out.push_str("<number>");
        } else {
            out.push_str(token);
        }
    }

    if out.chars().count() > max_chars {
        let mut t: String = out.chars().take(max_chars.saturating_sub(1)).collect();
        t.push('…');
        t
    } else {
        out
    }
}

/// Produces a strictly allow-listed sanitized step summary where `TypeText` payloads
/// are ALWAYS replaced by `<typed_text len=N submit=bool>` (DESIGN.md §6.6).
pub fn sanitize_action(action: &Action) -> (String, String) {
    match action {
        Action::Click { button, clicks, .. } => (
            "click".to_string(),
            format!("click({button}, clicks={clicks})"),
        ),
        Action::Move { relative, .. } => (
            "move".to_string(),
            if *relative {
                "move(relative)".to_string()
            } else {
                "move(hover)".to_string()
            },
        ),
        Action::Drag { .. } => ("drag".to_string(), "drag".to_string()),
        Action::Scroll { delta_x, delta_y, .. } => (
            "scroll".to_string(),
            format!("scroll(dx={delta_x}, dy={delta_y})"),
        ),
        Action::TypeText { text, submit } => (
            "type_text".to_string(),
            format!("<typed_text len={} submit={}>", text.chars().count(), submit),
        ),
        Action::PressKey { keys, hold_ms } => {
            let joined = keys.join("+");
            match hold_ms {
                Some(ms) => ("press_key".to_string(), format!("press_key({joined}, hold={ms}ms)")),
                None => ("press_key".to_string(), format!("press_key({joined})")),
            }
        }
        Action::Wait { ms, .. } => ("wait".to_string(), format!("wait({ms}ms)")),
        Action::RequestZoom { .. } => ("request_zoom".to_string(), "request_zoom".to_string()),
        Action::AskUser { .. } => ("ask_user".to_string(), "ask_user".to_string()),
        Action::Finish { status, .. } => ("finish".to_string(), format!("finish({status})")),
        Action::ConsultPlanner { .. } => {
            ("consult_planner".to_string(), "consult_planner".to_string())
        }
    }
}

/// Infers a clean app identifier from foreground executable & window title without leaking
/// personal document/chat names (strips generic hosts to title app suffix where possible).
pub fn normalize_app_label(fg_exe: &str, fg_title: &str) -> String {
    let exe = fg_exe.trim();
    if !exe.is_empty() && !is_generic_host_exe(exe) {
        let stem = exe
            .strip_suffix(".exe")
            .or_else(|| exe.strip_suffix(".EXE"))
            .unwrap_or(exe);
        return stem.to_string();
    }
    // For browser / generic host, take only the last dash-separated suffix (usually app/site brand)
    if let Some(last) = fg_title.rsplit(" - ").next() {
        let s = last.trim();
        if !s.is_empty() && s.chars().count() <= 32 {
            return sanitize_free_text(s, 32);
        }
    }
    if !exe.is_empty() {
        exe.to_string()
    } else {
        "Desktop".to_string()
    }
}

/// Loads a persisted trace directory into a sanitized `LearningTrace`.
/// Returns `None` whenever `learning_eligible == false`, `privacy_touched == true`,
/// or `meta.json` is missing/legacy (missing `learningEligible` defaults to `false`).
pub fn load_sanitized_trace_from_dir(trace_dir: &Path) -> Option<LearningTrace> {
    let meta_raw = fs::read_to_string(trace_dir.join("meta.json")).ok()?;
    let meta: TraceMeta = serde_json::from_str(&meta_raw).ok()?;
    if !meta.learning_eligible || meta.privacy_touched {
        return None;
    }

    let mut actions = Vec::new();
    let mut apps_set = HashSet::new();
    for app in &meta.involved_apps {
        let a = app.trim();
        if !a.is_empty() && !is_generic_host_exe(a) {
            apps_set.insert(a.to_string());
        }
    }

    if let Ok(jsonl) = fs::read_to_string(trace_dir.join("trace.jsonl")) {
        for line in jsonl.lines().take(60) {
            if let Ok(rec) = serde_json::from_str::<TraceStepRecord>(line) {
                let (kind, summary) = sanitize_action(&rec.action);
                actions.push(SanitizedStep {
                    step: rec.step,
                    app: String::new(),
                    action_kind: kind,
                    action_summary: summary,
                    reason: sanitize_free_text(&rec.thought_summary, 90),
                    guard_verdict: rec.guard_verdict,
                    receipt_code: rec.receipt.code,
                    screen_changed: rec.receipt.screen_changed,
                });
            }
        }
    }

    let mut involved_apps: Vec<String> = apps_set.into_iter().collect();
    involved_apps.sort();

    Some(LearningTrace {
        task_id: meta.task_id,
        finished_at: meta.finished_at.unwrap_or_else(now_ms),
        sanitized_goal: sanitize_free_text(&meta.goal, 160),
        involved_apps,
        sanitized_steers: Vec::new(),
        actions,
        memory_usage: meta.memory_usage,
        stagnation_events: 0,
        session_bypassed_ids: Vec::new(),
        bypass_succeeded: false,
        final_outcome: meta.final_status,
        sanitized_summary: String::new(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    #[test]
    fn sanitize_action_never_leaks_typed_text_payload() {
        let act = Action::TypeText {
            text: "MySuperSecretPassword123!".to_string(),
            submit: true,
        };
        let (kind, summary) = sanitize_action(&act);
        assert_eq!(kind, "type_text");
        assert!(!summary.contains("MySuperSecret"));
        assert_eq!(summary, "<typed_text len=25 submit=true>");
    }

    #[test]
    fn sanitize_free_text_scrubs_secrets_emails_and_paths() {
        let s = sanitize_free_text(
            "把 D:\\Work\\秘密账单\\report.xlsx 发给 alice@example.com，key sk-1234567890abcdef 手机号 13812345678",
            200,
        );
        assert!(!s.contains("秘密账单"));
        assert!(!s.contains("alice@example.com"));
        assert!(!s.contains("sk-1234567890"));
        assert!(!s.contains("13812345678"));
        assert!(s.contains("D:\\<path>"));
        assert!(s.contains("<email>"));
        assert!(s.contains("<redacted_secret>"));
        assert!(s.contains("<number>"));
    }

    #[test]
    fn legacy_trace_without_learning_eligible_field_is_rejected() {
        let dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("target")
            .join(format!("test_legacy_trace_{}", uuid::Uuid::new_v4()));
        fs::create_dir_all(&dir).unwrap();
        // Legacy meta.json lacking `learningEligible` must default to false and be skipped!
        let legacy_meta = r#"{
            "taskId": "old-1",
            "goal": "打开记事本",
            "controllerProvider": "bailian",
            "controllerModel": "qwen",
            "controllerProtocol": "ws",
            "plannerModel": null,
            "screenWidth": 1920,
            "screenHeight": 1080,
            "startedAt": 1000,
            "finishedAt": 2000,
            "finalStatus": "completed",
            "totalSteps": 3,
            "totalDurationMs": 1000,
            "totalTokens": 500,
            "estimatedCostCny": 0.01
        }"#;
        fs::write(dir.join("meta.json"), legacy_meta).unwrap();
        assert!(load_sanitized_trace_from_dir(&dir).is_none());
        let _ = fs::remove_dir_all(&dir);
    }
}
