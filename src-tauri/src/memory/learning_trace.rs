use serde::{Deserialize, Serialize};
use std::collections::HashSet;
use std::fs;
use std::path::Path;

use crate::memory::is_generic_host_exe;
use crate::model::Action;
use crate::telemetry::{MemoryUsageRecord, TraceMeta, TraceStepRecord};

/// Allow-listed, privacy-sanitized execution view passed to Learner & Dreaming models.
/// Raw `TypeText` payloads, local paths (including embedded/spaced/UNC), credentials, emails,
/// and raw generic-host window titles are scrubbed before ever leaving the process (DESIGN.md §6.6).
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

/// Scrubs potentially sensitive strings before sending ANY text to Learner or Dreaming (P0-02):
/// - Multi-token credentials: `Bearer <tok>`, `密码是 <val>`, `password: <val>`, `token=<val>`, `验证码 <val>`
/// - Embedded / spaced Windows paths (`打开D:\Private Files\客户名单.xlsx`) & UNC paths (`\\server\share\a.txt`)
/// - Prefixed API secrets (`sk-...`, `ghp_...`, `AKIA...`), emails, and long digit runs (phones/cards/IDs)
pub fn sanitize_free_text(raw: &str, max_chars: usize) -> String {
    let step1 = scrub_paths(raw);
    let step2 = scrub_multi_token_secrets(&step1);

    let mut out = String::with_capacity(step2.len().min(max_chars + 16));
    for token in step2.split_whitespace() {
        if !out.is_empty() {
            out.push(' ');
        }
        let lower = token.to_ascii_lowercase();
        let is_secret = lower.starts_with("sk-")
            || lower.starts_with("ghp_")
            || lower.starts_with("gho_")
            || lower.starts_with("akia")
            || lower.contains("password=")
            || lower.contains("passwd=")
            || lower.contains("token=")
            || lower.contains("apikey=")
            || lower.contains("api_key=")
            || lower.contains("secret=");
        let is_email = token.contains('@') && token.contains('.') && token.len() >= 6;
        let digit_count = token.chars().filter(|c| c.is_ascii_digit()).count();
        let is_long_digits = digit_count >= 8 && digit_count * 2 >= token.len();

        if is_secret {
            out.push_str("<redacted_secret>");
        } else if is_email {
            out.push_str("<email>");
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

/// Scrubs embedded Windows drive paths (including Chinese prefixes like `打开D:\...` and spaces
/// inside directory/file names) and UNC paths (`\\host\share\...`).
fn scrub_paths(input: &str) -> String {
    let chars: Vec<char> = input.chars().collect();
    let n = chars.len();
    let mut out = String::with_capacity(input.len());
    let mut i = 0;

    while i < n {
        // UNC path: `\\server\share...`
        if i + 2 < n && chars[i] == '\\' && chars[i + 1] == '\\' && !chars[i + 2].is_whitespace() {
            let mut j = i + 2;
            while j < n && !is_hard_path_stop(chars[j]) {
                if chars[j].is_whitespace() && !looks_like_path_continuation(&chars, j + 1) {
                    break;
                }
                j += 1;
            }
            out.push_str("<unc_path>");
            i = j;
            continue;
        }

        // Windows drive path anywhere in text (e.g. `打开D:\Private Files\客户名单.xlsx`)
        if i + 2 < n
            && chars[i].is_ascii_alphabetic()
            && chars[i + 1] == ':'
            && (chars[i + 2] == '\\' || chars[i + 2] == '/')
        {
            let prev_is_ascii_word = i > 0 && chars[i - 1].is_ascii_alphanumeric();
            if !prev_is_ascii_word {
                let drive = chars[i].to_ascii_uppercase();
                let mut j = i + 3;
                while j < n && !is_hard_path_stop(chars[j]) {
                    if chars[j].is_whitespace() && !looks_like_path_continuation(&chars, j + 1) {
                        break;
                    }
                    j += 1;
                }
                out.push_str(&format!("{drive}:\\<path>"));
                i = j;
                continue;
            }
        }

        out.push(chars[i]);
        i += 1;
    }

    out
}

fn is_hard_path_stop(c: char) -> bool {
    matches!(
        c,
        '\n' | '\r' | '\t' | '，' | '。' | '；' | ',' | ';' | '!' | '！' | '?' | '？' | '"' | '\'' | '“' | '”' | '（' | '）' | '(' | ')' | '[' | ']' | '<' | '>'
    )
}

/// Returns true if the text after a space continues a spaced path (e.g., `Private Files\报价.xlsx`).
fn looks_like_path_continuation(chars: &[char], start: usize) -> bool {
    let mut k = start;
    let limit = (start + 48).min(chars.len());
    while k < limit && !is_hard_path_stop(chars[k]) {
        if chars[k] == '\\' || chars[k] == '/' {
            return true;
        }
        if chars[k] == '.' && k + 2 < limit && chars[k + 1].is_ascii_alphabetic() {
            return true;
        }
        k += 1;
    }
    false
}

/// Dedicated stop predicate for secret/password values (P0-02):
/// Does NOT stop at `!`, `@`, `#`, `$`, `%`, `(`, `)`, `"`, `'` which routinely appear inside passwords!
fn is_secret_value_stop(c: char) -> bool {
    c.is_whitespace() || matches!(c, '，' | '。' | '；' | '！' | '？' | '\n' | '\r' | '\t')
}

/// Scrubs multi-token credentials such as `Bearer abcdef...`, `密码是 AbcDef!xyz`, `密码是 !AbcDefXYZ`,
/// `密码是 "AbcDefXYZ"`, `password: secret`, `验证码 123456`, `api key: sk-...`.
fn scrub_multi_token_secrets(input: &str) -> String {
    let keywords = [
        "bearer",
        "password",
        "passwd",
        "pwd",
        "apikey",
        "api_key",
        "secret",
        "token",
        "密码",
        "口令",
        "验证码",
        "密钥",
        "秘钥",
        "银行卡",
        "身份证",
    ];

    let chars: Vec<char> = input.chars().collect();
    let lower_chars: Vec<char> = input.to_lowercase().chars().collect();
    let n = chars.len();
    let mut out = String::with_capacity(input.len());
    let mut i = 0;

    while i < n {
        let mut matched_kw_len = None;
        for kw in &keywords {
            let kw_chars: Vec<char> = kw.chars().collect();
            let klen = kw_chars.len();
            if i + klen <= n && lower_chars[i..i + klen] == kw_chars[..] {
                let is_ascii_kw = kw.is_ascii();
                let prev_ok = !is_ascii_kw
                    || i == 0
                    || !chars[i - 1].is_ascii_alphanumeric();
                if prev_ok {
                    matched_kw_len = Some(klen);
                    break;
                }
            }
        }

        if let Some(klen) = matched_kw_len {
            let mut j = i + klen;
            let mut saw_sep = false;
            while j < n
                && (chars[j].is_whitespace()
                    || matches!(chars[j], ':' | '：' | '=' | '是' | '为'))
            {
                saw_sep = true;
                j += 1;
            }
            if saw_sep && j < n && !is_secret_value_stop(chars[j]) {
                // Support quoted secrets like `密码是 "AbcDef!xyz"` or `password: 'my secret'`
                if matches!(chars[j], '"' | '\'' | '“') {
                    let close_quote = if chars[j] == '“' { '”' } else { chars[j] };
                    j += 1;
                    while j < n && chars[j] != close_quote && chars[j] != '\n' {
                        j += 1;
                    }
                    if j < n && chars[j] == close_quote {
                        j += 1;
                    }
                } else {
                    while j < n && !is_secret_value_stop(chars[j]) {
                        j += 1;
                    }
                }
                out.push_str("<redacted_secret>");
                i = j;
                continue;
            }
        }

        out.push(chars[i]);
        i += 1;
    }

    out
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

/// Sanitizes step `reason`: for `TypeText`, ALWAYS omits free-text reason so typed secrets
/// cannot echo back through the controller's rationale (P0-02).
pub fn sanitize_step_reason(action: &Action, reason: &str) -> String {
    if matches!(action, Action::TypeText { .. }) {
        return String::new();
    }
    sanitize_free_text(reason, 90)
}

/// Infers a safe app identifier from foreground executable & window title without leaking
/// personal document/chat/approval titles on generic hosts (P0-02).
pub fn normalize_app_label(fg_exe: &str, fg_title: &str) -> String {
    let exe = fg_exe.trim();
    if !exe.is_empty() && !is_generic_host_exe(exe) {
        let stem = exe
            .strip_suffix(".exe")
            .or_else(|| exe.strip_suffix(".EXE"))
            .unwrap_or(exe);
        return stem.to_string();
    }

    // For generic hosts (browsers, explorer, terminal), ONLY emit recognized brand suffixes,
    // NEVER leak raw arbitrary window titles like "张三的合同审批"!
    let lower_title = fg_title.to_lowercase();
    let known_brands = [
        ("github", "GitHub"),
        ("gmail", "Gmail"),
        ("outlook", "Outlook"),
        ("notion", "Notion"),
        ("figma", "Figma"),
        ("feishu", "飞书"),
        ("飞书", "飞书"),
        ("钉钉", "钉钉"),
        ("微信", "微信"),
        ("bilibili", "Bilibili"),
        ("youtube", "YouTube"),
        ("microsoft edge", "Edge"),
        ("google chrome", "Chrome"),
        ("firefox", "Firefox"),
    ];
    for (needle, brand) in known_brands {
        if lower_title.contains(needle) {
            return brand.to_string();
        }
    }

    if !exe.is_empty() {
        exe.to_string()
    } else {
        "Desktop".to_string()
    }
}

/// Loads a persisted trace directory into a sanitized `LearningTrace`.
/// Returns `None` whenever:
/// - `learning_eligible == false` or `privacy_touched == true`
/// - `meta.json` is missing/legacy (missing `learningEligible` defaults to `false`)
/// - Trace did not finish cleanly (`finished_at.is_none()` or `final_status == "running"`, P0-01 Path C)
pub fn load_sanitized_trace_from_dir(trace_dir: &Path) -> Option<LearningTrace> {
    let meta_raw = fs::read_to_string(trace_dir.join("meta.json")).ok()?;
    let meta: TraceMeta = serde_json::from_str(&meta_raw).ok()?;
    let finished_at = meta.finished_at?;
    if !meta.learning_eligible || meta.privacy_touched || meta.final_status == "running" {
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
                let reason = sanitize_step_reason(&rec.action, &rec.thought_summary);
                actions.push(SanitizedStep {
                    step: rec.step,
                    app: String::new(),
                    action_kind: kind,
                    action_summary: summary,
                    reason,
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
        finished_at,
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
    fn sanitize_action_and_reason_never_leak_typed_text_payload() {
        let act = Action::TypeText {
            text: "MySuperSecretPassword123!".to_string(),
            submit: true,
        };
        let (kind, summary) = sanitize_action(&act);
        assert_eq!(kind, "type_text");
        assert!(!summary.contains("MySuperSecret"));
        assert_eq!(summary, "<typed_text len=25 submit=true>");
        // P0-02: TypeText reason must be completely stripped
        assert_eq!(
            sanitize_step_reason(&act, "输入密码 MySuperSecretPassword123!"),
            ""
        );
    }

    #[test]
    fn sanitize_free_text_scrubs_bearer_passwords_embedded_and_spaced_paths() {
        // P0-02 regression cases
        let s1 = sanitize_free_text("请求头 Bearer abcdefghijklmnop12345 认证", 200);
        assert!(!s1.contains("abcdefghijklmnop"));
        assert!(s1.contains("<redacted_secret>"));

        let s2 = sanitize_free_text("密码是 AbcDef!xyz 请妥善保存", 200);
        assert!(!s2.contains("AbcDef"));
        assert!(!s2.contains("!xyz"));
        assert!(!s2.contains("xyz"));
        assert!(s2.contains("<redacted_secret>"));

        let s2b = sanitize_free_text("密码是 !LeadingBang99 和 密码是 \"QuotedPass!88\"", 200);
        assert!(!s2b.contains("LeadingBang"));
        assert!(!s2b.contains("99"));
        assert!(!s2b.contains("QuotedPass"));
        assert!(!s2b.contains("88"));

        let s3 = sanitize_free_text("打开D:\\客户资料\\报价.xlsx 并导出 PDF", 200);
        assert!(!s3.contains("客户资料"));
        assert!(!s3.contains("报价.xlsx"));
        assert!(s3.contains("D:\\<path>"));

        let s4 = sanitize_free_text("打开 D:\\Private Files\\客户名单.xlsx 查看", 200);
        assert!(!s4.contains("Private Files"));
        assert!(!s4.contains("客户名单"));
        assert!(s4.contains("D:\\<path>"));

        let s5 = sanitize_free_text("读取 \\\\corp-fs\\hr\\salary.xlsx", 200);
        assert!(!s5.contains("salary.xlsx"));
        assert!(s5.contains("<unc_path>"));

        // Generic host personal window title must NOT become app name
        assert_eq!(normalize_app_label("chrome.exe", "张三的合同审批"), "chrome.exe");
        assert_eq!(normalize_app_label("msedge.exe", "Issues · GitHub - Microsoft Edge"), "GitHub");
    }

    #[test]
    fn legacy_and_unfinished_traces_are_rejected() {
        let dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("target")
            .join(format!("test_legacy_trace_{}", uuid::Uuid::new_v4()));
        fs::create_dir_all(&dir).unwrap();

        // 1. Legacy meta.json lacking `learningEligible`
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

        // 2. Unfinished / crashed trace (finishedAt = null, finalStatus = "running") MUST be rejected (P0-01)
        let running_meta = r#"{
            "taskId": "crash-1",
            "goal": "打开记事本",
            "controllerProvider": "bailian",
            "controllerModel": "qwen",
            "controllerProtocol": "ws",
            "plannerModel": null,
            "screenWidth": 1920,
            "screenHeight": 1080,
            "startedAt": 1000,
            "finishedAt": null,
            "finalStatus": "running",
            "totalSteps": 1,
            "totalDurationMs": 0,
            "totalTokens": 0,
            "estimatedCostCny": 0.0,
            "learningEligible": true
        }"#;
        fs::write(dir.join("meta.json"), running_meta).unwrap();
        assert!(load_sanitized_trace_from_dir(&dir).is_none());

        let _ = fs::remove_dir_all(&dir);
    }
}
