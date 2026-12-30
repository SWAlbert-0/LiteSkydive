use base64::engine::general_purpose::STANDARD as BASE64;
use base64::Engine;
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant};

use crate::config::{AppConfig, ProviderProfile};
use crate::model::qwen_realtime::ensure_jpeg_within_limit;
use crate::model::TokenUsage;

/// Hard wall-clock timeout for every on-demand Planner call (strictly inside 6~8s constraint).
pub const PLANNER_HARD_TIMEOUT_SECS: u64 = 7;

/// Bounded output token budget so Planner stays concise and returns structured JSON quickly.
pub const PLANNER_MAX_TOKENS: u32 = 512;

/// Kept-alive HTTP client pool for zero-startup-cost on-demand Planner calls (7s hard SLA).
fn planner_http_client() -> &'static reqwest::Client {
    static CLIENT: OnceLock<reqwest::Client> = OnceLock::new();
    CLIENT.get_or_init(|| {
        reqwest::Client::builder()
            .connect_timeout(Duration::from_secs(5))
            .timeout(Duration::from_secs(PLANNER_HARD_TIMEOUT_SECS))
            .pool_idle_timeout(Duration::from_secs(90))
            .build()
            .unwrap_or_else(|_| reqwest::Client::new())
    })
}

/// Shared keep-alive HTTP client pool for offline/interactive text memory roles (`Dreaming`,
/// `Learner`, `NL Memory`), avoiding per-call cold TLS handshakes while allowing per-request
/// `.timeout(...)` budgets suited to reasoning models (e.g. `MiniMax-M4`).
fn text_role_http_client() -> &'static reqwest::Client {
    static CLIENT: OnceLock<reqwest::Client> = OnceLock::new();
    CLIENT.get_or_init(|| {
        reqwest::Client::builder()
            .connect_timeout(Duration::from_secs(10))
            .pool_idle_timeout(Duration::from_secs(90))
            .build()
            .unwrap_or_else(|_| reqwest::Client::new())
    })
}

/// Categorized failure reason for memory-role HTTP calls so logs and Settings UI can distinguish
/// connect vs inference timeouts, network/TLS issues, response-read drops (non-retryable), auth
/// failures, invalid model configs, rate limits, preemption, and bad JSON — without leaking secrets.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TextRoleError {
    PrivacyShielded,
    Preempted,
    BudgetExceeded,
    NotConfigured(String),
    ConnectTimeout { connect_timeout_secs: u64, elapsed_ms: u64 },
    Timeout { timeout_secs: u64, elapsed_ms: u64 },
    ConnectFailed { elapsed_ms: u64 },
    Network { elapsed_ms: u64 },
    ResponseReadFailed { status: u16, elapsed_ms: u64 },
    Auth { status: u16, safe_code: String },
    ModelConfig { status: u16, safe_code: String },
    RateLimited { status: u16, safe_code: String },
    ServerError { status: u16, safe_code: String },
    InvalidJson,
}

impl TextRoleError {
    /// Short safe error category tag for structured logs (never contains raw response text).
    pub fn kind_label(&self) -> &'static str {
        match self {
            TextRoleError::PrivacyShielded => "privacy_shielded",
            TextRoleError::Preempted => "preempted",
            TextRoleError::BudgetExceeded => "budget_exceeded",
            TextRoleError::NotConfigured(_) => "not_configured",
            TextRoleError::ConnectTimeout { .. } => "connect_timeout",
            TextRoleError::Timeout { .. } => "inference_timeout",
            TextRoleError::ConnectFailed { .. } => "connect_failed",
            TextRoleError::Network { .. } => "network_error",
            TextRoleError::ResponseReadFailed { .. } => "response_read_failed",
            TextRoleError::Auth { .. } => "auth_error",
            TextRoleError::ModelConfig { .. } => "model_config_error",
            TextRoleError::RateLimited { .. } => "rate_limited",
            TextRoleError::ServerError { .. } => "server_error",
            TextRoleError::InvalidJson => "invalid_json",
        }
    }

    /// Returns whether a single transient backoff retry is safe without risking duplicate billing (P1-01):
    /// ONLY retries pre-inference connection failures (`ConnectFailed` / `ConnectTimeout`) or
    /// server-side `5xx` errors (`ServerError`). NEVER retries HTTP 2xx body read drops, auth,
    /// model config, rate limit, full inference timeouts, preemption, or privacy blocks!
    pub fn is_transient_retryable(&self) -> bool {
        matches!(
            self,
            TextRoleError::ConnectFailed { .. }
                | TextRoleError::ConnectTimeout { .. }
                | TextRoleError::ServerError { .. }
        )
    }

    /// Formats a clear, actionable Chinese message for Settings UI / pill feedback while assuring
    /// the user that existing memories were preserved untouched.
    pub fn user_message(&self, model: &str) -> String {
        let model_label = if model.trim().is_empty() {
            "规划模型"
        } else {
            model.trim()
        };
        match self {
            TextRoleError::PrivacyShielded => "隐私遮蔽已开启，已中止请求".to_string(),
            TextRoleError::Preempted => "任务已启动或设置变更，本次整理已自动让路".to_string(),
            TextRoleError::BudgetExceeded => {
                "今日费用已达上限，已中止远端记忆调用（已有记忆已保留）".to_string()
            }
            TextRoleError::NotConfigured(msg) => msg.clone(),
            TextRoleError::ConnectTimeout { elapsed_ms, .. } => {
                let secs = (*elapsed_ms as f64 / 1000.0).ceil().max(1.0) as u64;
                format!(
                    "连接规划模型接口超时（耗时约 {secs} 秒），已有记忆已保留，请检查网络、代理或接口地址后重试"
                )
            }
            TextRoleError::Timeout { timeout_secs, elapsed_ms } => {
                let actual_s = (*elapsed_ms as f64 / 1000.0).ceil().max(1.0) as u64;
                let display_s = actual_s.min(*timeout_secs);
                format!(
                    "规划模型（{model_label}）推理响应超时（已等待 {display_s} 秒），已有记忆已保留，请重试或换用响应更快的规划模型"
                )
            }
            TextRoleError::ConnectFailed { .. } | TextRoleError::Network { .. } => {
                "无法连接到规划模型接口（网络、TLS 或代理异常），已有记忆已保留，请检查网络连接或接口地址后重试".to_string()
            }
            TextRoleError::ResponseReadFailed { status, .. } => format!(
                "已收到规划模型响应（HTTP {status}），但读取结果时连接中断，为避免重复计费未自动重试；已有记忆已保留，请稍后重试"
            ),
            TextRoleError::Auth { status, .. } => format!(
                "规划模型鉴权失败（HTTP {status}），请检查「模型与接口」中对应服务商的 API Key 是否有效"
            ),
            TextRoleError::ModelConfig { status, safe_code } => {
                if safe_code.is_empty() {
                    format!("规划模型配置或参数错误（HTTP {status}），请检查模型名称与接口地址")
                } else {
                    format!("规划模型配置错误（HTTP {status}，错误码 {safe_code}），请检查「模型与接口」中的模型名称与接口地址")
                }
            }
            TextRoleError::RateLimited { status, .. } => format!(
                "规划模型触发限流或配额不足（HTTP {status}），已有记忆已保留，请稍后重试"
            ),
            TextRoleError::ServerError { status, .. } => format!(
                "规划模型服务商暂时异常（HTTP {status}），已有记忆已保留，请稍后重试"
            ),
            TextRoleError::InvalidJson => format!(
                "规划模型（{model_label}）返回格式无法解析（可能因思考过程过长被截断），已有记忆已保留，请重试"
            ),
        }
    }
}

/// Returns true if an ASCII token looks like an API secret, OAuth/JWT token, or long credential
/// rather than a legitimate provider error code (e.g. `invalid_api_key`, `model_not_found`, `1004`).
pub fn looks_like_secret_token(s: &str) -> bool {
    let lower = s.to_ascii_lowercase();
    let secret_prefixes = [
        "sk-", "pk-", "rk-", "ghp_", "gho_", "ghu_", "ghs_", "akia", "xoxb-", "xoxp-", "aiza",
        "eyj", "ya29.", "bearer_",
    ];
    if secret_prefixes.iter().any(|p| lower.starts_with(p)) {
        return true;
    }
    let digit_count = s.chars().filter(|c| c.is_ascii_digit()).count();
    let letter_count = s.chars().filter(|c| c.is_ascii_alphabetic()).count();
    // Long numeric sequence (phone / card / numeric key), while allowing short numeric error codes (e.g. 1004)
    if digit_count >= 8 {
        return true;
    }
    // High-entropy mixed letter+digit token without underscore (e.g. `tok-a1b2c3d4e5f6g7h8`)
    if s.len() >= 18 && digit_count >= 4 && letter_count >= 4 && !s.contains('_') {
        return true;
    }
    false
}

/// Strictly allow-lists provider `finish_reason` values before structured logging (P1-02).
pub fn sanitize_finish_reason(raw: Option<&str>) -> &'static str {
    match raw.map(|s| s.trim().to_ascii_lowercase()).as_deref() {
        Some("stop") => "stop",
        Some("length") => "length",
        Some("tool_calls") => "tool_calls",
        Some("content_filter") => "content_filter",
        Some("function_call") => "function_call",
        Some("end_turn") => "end_turn",
        Some("max_tokens") => "max_tokens",
        Some("safety") => "safety",
        Some("recitation") => "recitation",
        _ => "unknown",
    }
}

/// Strips URL userinfo (`user:pass@`), secret-like URL path segments, and query/fragment strings
/// (`?api_key=...`), and scrubs credentials/paths/emails via `sanitize_free_text` (P1-02, P1-03).
pub fn sanitize_diagnostic_text(raw: &str, max_chars: usize) -> String {
    let mut cleaned = String::with_capacity(raw.len().min(max_chars + 32));
    for token in raw.split_whitespace() {
        if !cleaned.is_empty() {
            cleaned.push(' ');
        }
        let lower = token.to_ascii_lowercase();
        if lower.contains("http://") || lower.contains("https://") {
            let trimmed = token.trim_matches(|c: char| matches!(c, '(' | ')' | '"' | '\'' | ',' | ';'));
            if let Some(scheme_end) = trimmed.find("://") {
                let scheme = &trimmed[..scheme_end + 3];
                let after_scheme = &trimmed[scheme_end + 3..];
                // Strip query/fragment first
                let no_query = after_scheme
                    .split(&['?', '#'][..])
                    .next()
                    .unwrap_or(after_scheme);
                // Strip userinfo (`user:pass@host/...` -> `host/...`) AND secret-like path segments
                let authority_and_path = match no_query.find('/') {
                    Some(slash) => {
                        let auth = &no_query[..slash];
                        let raw_path = &no_query[slash..];
                        let host = auth.rsplit('@').next().unwrap_or(auth);
                        let safe_path: String = raw_path
                            .split('/')
                            .map(|seg| {
                                let seg_l = seg.to_ascii_lowercase();
                                if seg.is_empty() {
                                    ""
                                } else if looks_like_secret_token(seg)
                                    || seg_l.contains("key=")
                                    || seg_l.contains("token=")
                                    || seg_l.contains("secret=")
                                {
                                    "<redacted>"
                                } else {
                                    seg
                                }
                            })
                            .collect::<Vec<&str>>()
                            .join("/");
                        format!("{host}{safe_path}")
                    }
                    None => no_query.rsplit('@').next().unwrap_or(no_query).to_string(),
                };
                cleaned.push_str(scheme);
                cleaned.push_str(&authority_and_path);
                continue;
            }
        }
        let trimmed_tok = token.trim_matches(|c: char| {
            matches!(c, '(' | ')' | '"' | '\'' | ',' | ';' | '[' | ']' | '{' | '}')
        });
        if looks_like_secret_token(trimmed_tok) {
            cleaned.push_str("<redacted_secret>");
            continue;
        }
        cleaned.push_str(token);
    }
    crate::memory::learning_trace::sanitize_free_text(&cleaned, max_chars)
}

/// Formats sanitized `reqwest::Error` diagnostic tags & cause chain (stripping URL credentials,
/// query strings, and secrets — P1-03) so logs always show timeout/connect root cause safely.
pub fn describe_reqwest_error(err: &reqwest::Error) -> String {
    use std::error::Error as StdError;
    let mut causes = Vec::new();
    let mut cur: Option<&(dyn StdError + 'static)> = err.source();
    while let Some(src) = cur {
        let s = sanitize_diagnostic_text(&src.to_string(), 120);
        if !s.is_empty() && causes.last().map(|p: &String| p != &s).unwrap_or(true) {
            causes.push(s);
        }
        cur = src.source();
    }
    let cause_str = if causes.is_empty() {
        sanitize_diagnostic_text(&err.to_string(), 120)
    } else {
        causes.join(" -> ")
    };
    format!(
        "timeout={} connect={} request={} body={} decode={} cause=\"{}\"",
        err.is_timeout(),
        err.is_connect(),
        err.is_request(),
        err.is_body(),
        err.is_decode(),
        cause_str
    )
}

/// Extracts ONLY a short machine error code/type (strictly ASCII identifier/digits, never raw
/// echoed prompt/preference text) from a provider JSON error body (P1-03).
pub fn extract_safe_provider_error_code(raw_body: &str) -> String {
    let Ok(v) = serde_json::from_str::<Value>(raw_body) else {
        return String::new();
    };
    let candidates = [
        v.get("error").and_then(|e| e.get("code")),
        v.get("error").and_then(|e| e.get("type")),
        v.get("base_resp").and_then(|b| b.get("status_code")),
        v.get("code"),
    ];
    for c in candidates.into_iter().flatten() {
        let s = match c {
            Value::String(s) => s.trim().to_string(),
            Value::Number(n) => n.to_string(),
            _ => continue,
        };
        if !s.is_empty()
            && s.len() <= 40
            && s.chars()
                .all(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '_' | '-' | '.'))
            && !looks_like_secret_token(&s)
        {
            return s;
        }
    }
    String::new()
}

/// Classifies non-2xx HTTP responses into structured `TextRoleError` variants using ONLY
/// sanitized machine error codes (zero raw provider response echo — P1-03).
pub fn classify_http_status_error(status: u16, raw_body: &str) -> TextRoleError {
    let safe_code = extract_safe_provider_error_code(raw_body);
    match status {
        401 | 403 => TextRoleError::Auth { status, safe_code },
        402 | 429 => TextRoleError::RateLimited { status, safe_code },
        500..=599 => TextRoleError::ServerError { status, safe_code },
        _ => TextRoleError::ModelConfig { status, safe_code },
    }
}

/// Minimal stateless snapshot passed to the Planner for consultation, unsticking, or verification.
#[derive(Debug, Clone, Default)]
pub struct PlannerContext {
    pub goal: String,
    pub steer_history: String,
    pub scratchpad: String,
    pub recent_steps: String,
    pub question_or_reason: String,
    pub foreground_exe: String,
    pub foreground_title: String,
    pub screenshot_jpeg_b64: Option<String>,
    /// Tier-2 role-scoped memory recall (ONLY injected for `consult_planner`, NEVER for `verify_completion`).
    pub memory_context: String,
}

/// Structured advice returned by Planner for controller consultation or stagnation recovery.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PlannerAdvice {
    #[serde(default)]
    pub diagnosis: String,
    #[serde(default, alias = "next_steps")]
    pub next_steps: Vec<String>,
    #[serde(default)]
    pub advice: String,
    #[serde(default, alias = "should_ask_user")]
    pub should_ask_user: bool,
}

impl PlannerAdvice {
    /// Formats structured Planner advice into a compact, actionable Chinese guidance block.
    pub fn format_for_controller(&self) -> String {
        let mut parts = Vec::new();
        if !self.diagnosis.trim().is_empty() {
            parts.push(format!("诊断：{}", self.diagnosis.trim()));
        }
        if !self.advice.trim().is_empty() {
            parts.push(format!("建议：{}", self.advice.trim()));
        }
        if !self.next_steps.is_empty() {
            let steps: Vec<String> = self
                .next_steps
                .iter()
                .map(|s| s.trim())
                .filter(|s| !s.is_empty())
                .take(4)
                .enumerate()
                .map(|(i, s)| format!("{}. {}", i + 1, s))
                .collect();
            if !steps.is_empty() {
                parts.push(format!("推荐步骤：{}", steps.join("；")));
            }
        }
        if self.should_ask_user {
            parts.push("提示：该阻塞可能需要调用 ask_user 请求用户协助。".to_string());
        }
        if parts.is_empty() {
            "规划模型未给出具体变更建议，请结合最新桌面画面尝试替代路径。".to_string()
        } else {
            parts.join("\n")
        }
    }
}

/// Five-state verdict for conditional task completion verification.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum VerifyVerdict {
    Completed,
    Incomplete,
    StaleScreen,
    InsufficientEvidence,
    NeedsUser,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct VerifyResult {
    pub verdict: VerifyVerdict,
    #[serde(default)]
    pub reason: String,
}

#[derive(Debug, Clone)]
pub struct PlannerCallOutcome<T> {
    /// `None` if JSON parsing failed while HTTP call still succeeded (so `usage` can still be accounted, P1-04).
    pub data: Option<T>,
    pub usage: Option<TokenUsage>,
    pub latency_ms: u64,
    pub used_vision: bool,
}

/// Heuristic check determining whether a Planner model supports vision inputs (`image_url`).
/// Defaults to multimodal unless the model name matches known text-only models.
/// If a model unexpectedly rejects images with HTTP 400, the HTTP caller automatically retries text-only.
pub fn model_supports_vision(_provider_id: &str, model: &str) -> bool {
    let m = model.trim().to_ascii_lowercase();
    if m.is_empty() {
        return false;
    }

    // Explicit vision/multimodal markers override generic family checks
    if m.contains("vl")
        || m.contains("vision")
        || m.contains("omni")
        || m.contains("glm-4v")
        || m.contains("glm-4.1v")
        || m.contains("glm-4.5v")
        || m.contains("gpt-4o")
        || m.contains("gpt-4.1")
        || m.contains("pixtral")
        || m.contains("llava")
    {
        return true;
    }

    // Known text-only model heuristics
    if m.contains("deepseek-chat")
        || m.contains("deepseek-reasoner")
        || m.contains("deepseek-r1")
        || m.contains("deepseek-v3")
        || m == "o1"
        || m.starts_with("o1-")
        || m.starts_with("o3-mini")
        || m.contains("glm-4-flash")
        || m.contains("glm-4-air")
        || m.contains("glm-4-plus")
        || m.contains("glm-4-long")
        || m == "glm-4"
        || m.contains("qwen-turbo")
        || m.contains("qwen-plus")
        || m.contains("qwen-max")
        || m.contains("qwen-long")
        || m.contains("moonshot-v1")
        || m.contains("minimax-text")
        || m.contains("text-only")
    {
        return false;
    }

    true
}

/// Builds an OpenAI-compatible `/chat/completions` JSON payload with provider-specific low-thinking
/// constraints and automatic multimodal/text-only message formatting.
pub fn build_planner_request_body(
    provider_id: &str,
    model: &str,
    system_prompt: &str,
    user_text: &str,
    image_jpeg_b64: Option<&str>,
    max_tokens: u32,
) -> Value {
    let user_content = match image_jpeg_b64.filter(|s| !s.trim().is_empty()) {
        Some(b64) => json!([
            {
                "type": "text",
                "text": user_text
            },
            {
                "type": "image_url",
                "image_url": {
                    "url": format!("data:image/jpeg;base64,{b64}")
                }
            }
        ]),
        None => Value::String(user_text.to_string()),
    };

    let mut body = json!({
        "model": model.trim(),
        "messages": [
            { "role": "system", "content": system_prompt },
            { "role": "user", "content": user_content }
        ],
        "max_tokens": max_tokens,
        "temperature": 0.2
    });

    // Provider-specific low-thinking parameters (avoid sending unsupported fields that cause HTTP 400)
    if let Some(obj) = body.as_object_mut() {
        match provider_id.trim().to_ascii_lowercase().as_str() {
            "bailian" => {
                obj.insert("enable_thinking".to_string(), Value::Bool(false));
            }
            "openai" => {
                obj.insert(
                    "reasoning_effort".to_string(),
                    Value::String("low".to_string()),
                );
            }
            // MiniMax and generic OpenAI-compatible providers: do NOT attach `enable_thinking` or `reasoning_effort`
            _ => {}
        }
    }

    body
}

/// Detects HTTP 400/422 responses specifically indicating the target model does not accept image/vision inputs.
/// Avoids matching unrelated parameter errors like `"does not support parameter reasoning_effort"` (P2-02).
pub fn is_vision_unsupported_error(status_code: u16, body: &str) -> bool {
    if status_code != 400 && status_code != 422 {
        return false;
    }
    let lower = body.to_ascii_lowercase();
    let mentions_media = lower.contains("image_url")
        || lower.contains("image")
        || lower.contains("vision")
        || lower.contains("modality")
        || lower.contains("multimodal")
        || lower.contains("unsupported media")
        || lower.contains("content must be a string");
    mentions_media
}

/// Extracts the first balanced JSON object `{...}` from a model reply, tolerating markdown
/// ```` ```json ... ``` ```` code fences, closed `<think>...</think>` blocks, and surrounding prose.
/// Rejects unclosed `<think>` blocks so preliminary hypotheses are never mistaken for final verdicts (P2-04).
pub fn extract_first_json_object(raw: &str) -> Option<&str> {
    let search_slice = if let Some(open_idx) = raw.find("<think>") {
        let close_idx = raw[open_idx..].find("</think>")?;
        &raw[open_idx + close_idx + "</think>".len()..]
    } else if let Some(close_idx) = raw.find("</think>") {
        &raw[close_idx + "</think>".len()..]
    } else {
        raw
    };

    let bytes = search_slice.as_bytes();
    let mut start: Option<usize> = None;
    let mut depth: usize = 0;
    let mut in_string = false;
    let mut escaped = false;

    for (i, &b) in bytes.iter().enumerate() {
        if in_string {
            if escaped {
                escaped = false;
            } else if b == b'\\' {
                escaped = true;
            } else if b == b'"' {
                in_string = false;
            }
            continue;
        }

        match b {
            b'"' => {
                if start.is_some() {
                    in_string = true;
                }
            }
            b'{' => {
                if start.is_none() {
                    start = Some(i);
                }
                depth += 1;
            }
            b'}' => {
                if depth > 0 {
                    depth -= 1;
                    if depth == 0 {
                        if let Some(s) = start {
                            return Some(&search_slice[s..=i]);
                        }
                    }
                }
            }
            _ => {}
        }
    }

    None
}

/// Tolerantly parses structured JSON `T` from raw Planner output; returns `None` on failure without panicking.
pub fn parse_planner_json<T: DeserializeOwned>(raw: &str) -> Option<T> {
    let slice = extract_first_json_object(raw)?;
    serde_json::from_str::<T>(slice).ok()
}

fn validate_planner_provider<'a>(cfg: &'a AppConfig) -> Result<&'a ProviderProfile, TextRoleError> {
    if !cfg.planner_enabled {
        return Err(TextRoleError::NotConfigured(
            "请先在「模型与接口」中启用规划模型".to_string(),
        ));
    }
    if cfg.planner_model.trim().is_empty() {
        return Err(TextRoleError::NotConfigured(
            "规划模型名称为空，请在「模型与接口」中填写规划模型".to_string(),
        ));
    }
    let Some(provider) = cfg
        .providers
        .iter()
        .find(|p| p.id == cfg.planner_provider)
    else {
        return Err(TextRoleError::NotConfigured(format!(
            "未找到规划模型服务商「{}」，请在「模型与接口」中重新选择",
            cfg.planner_provider
        )));
    };
    if provider.api_base.trim().is_empty() {
        return Err(TextRoleError::NotConfigured(format!(
            "规划模型服务商「{}」的接口地址（Base URL）为空",
            provider.name
        )));
    }
    if provider.id != "ollama" && provider.api_key.trim().is_empty() {
        return Err(TextRoleError::NotConfigured(format!(
            "规划模型服务商「{}」尚未填写 API Key，请在「模型与接口」中配置",
            provider.name
        )));
    }
    Ok(provider)
}

fn find_planner_provider<'a>(cfg: &'a AppConfig) -> Option<&'a ProviderProfile> {
    validate_planner_provider(cfg).ok()
}

fn cap_screenshot_b64(b64: &str) -> Option<String> {
    let bytes = BASE64.decode(b64).ok()?;
    let capped = ensure_jpeg_within_limit(&bytes).ok()?;
    Some(BASE64.encode(capped))
}

fn extract_assistant_text(resp_json: &Value) -> Option<String> {
    let msg = resp_json
        .get("choices")?
        .as_array()?
        .first()?
        .get("message")?;
    let content = msg.get("content")?;
    if let Some(s) = content.as_str() {
        return Some(s.to_string());
    }
    if let Some(arr) = content.as_array() {
        let mut combined = String::new();
        for part in arr {
            if let Some(t) = part.get("text").and_then(|x| x.as_str()) {
                combined.push_str(t);
            }
        }
        if !combined.is_empty() {
            return Some(combined);
        }
    }
    None
}

fn extract_usage(resp_json: &Value) -> Option<TokenUsage> {
    let u = resp_json.get("usage")?;
    let input_tokens = u
        .get("prompt_tokens")
        .or_else(|| u.get("input_tokens"))
        .and_then(|v| v.as_u64())
        .unwrap_or(0);
    let output_tokens = u
        .get("completion_tokens")
        .or_else(|| u.get("output_tokens"))
        .and_then(|v| v.as_u64())
        .unwrap_or(0);
    if input_tokens > 0 || output_tokens > 0 {
        Some(TokenUsage {
            input_tokens,
            output_tokens,
        })
    } else {
        None
    }
}

async fn execute_planner_call<T: DeserializeOwned>(
    cfg: &AppConfig,
    system_prompt: &str,
    user_text: &str,
    screenshot_jpeg_b64: Option<&str>,
    privacy_shield: Option<&Arc<AtomicBool>>,
) -> Option<PlannerCallOutcome<T>> {
    if privacy_shield.is_some_and(|f| f.load(Ordering::Acquire)) {
        return None;
    }
    let provider = find_planner_provider(cfg)?;
    let model = cfg.planner_model.trim().to_string();
    let base = provider.api_base.trim().trim_end_matches('/').to_string();
    let url = format!("{base}/chat/completions");
    let api_key = provider.api_key.trim().to_string();
    let provider_id = provider.id.clone();

    let raw_image = screenshot_jpeg_b64
        .filter(|s| !s.trim().is_empty())
        .map(|s| s.to_string());
    let model_wants_vision = model_supports_vision(&provider_id, &model);

    // P1-06: start hard 7s deadline BEFORE JPEG re-compression and offload compression to spawn_blocking
    let started = Instant::now();
    let fut = async {
        let capped_image = if model_wants_vision {
            match raw_image {
                Some(img_b64) => tokio::task::spawn_blocking(move || cap_screenshot_b64(&img_b64))
                    .await
                    .ok()
                    .flatten(),
                None => None,
            }
        } else {
            None
        };
        let initial_use_vision = capped_image.is_some();

        let client = planner_http_client();
        let mut use_vision = initial_use_vision;

        for attempt in 0..2 {
            // P0-02: final lock-free privacy check right before EVERY HTTP submit (including fallback retry)
            if privacy_shield.is_some_and(|f| f.load(Ordering::Acquire)) {
                tracing::info!(provider = %provider_id, "HTTP 发送前检测到隐私遮蔽开启，中止 Planner 请求");
                return None;
            }
            let img_arg = if use_vision {
                capped_image.as_deref()
            } else {
                None
            };
            let body = build_planner_request_body(
                &provider_id,
                &model,
                system_prompt,
                user_text,
                img_arg,
                PLANNER_MAX_TOKENS,
            );

            let mut req = client.post(&url).json(&body);
            if !api_key.is_empty() {
                req = req.bearer_auth(&api_key);
            }

            let resp = match req.send().await {
                Ok(r) => r,
                Err(e) => {
                    tracing::warn!(
                        provider = %provider_id,
                        model = %model,
                        elapsed_ms = started.elapsed().as_millis() as u64,
                        detail = %describe_reqwest_error(&e),
                        "Planner HTTP 请求失败"
                    );
                    return None;
                }
            };

            let status = resp.status();
            let raw_body = resp.text().await.unwrap_or_default();

            if !status.is_success() {
                if attempt == 0
                    && use_vision
                    && is_vision_unsupported_error(status.as_u16(), &raw_body)
                {
                    tracing::info!(
                        provider = %provider_id,
                        model = %model,
                        status = status.as_u16(),
                        "Planner 模型不支持图片输入，自动降级为纯文本重试 1 次"
                    );
                    use_vision = false;
                    continue;
                }
                let preview: String = raw_body.chars().take(200).collect();
                tracing::warn!(
                    provider = %provider_id,
                    model = %model,
                    status = status.as_u16(),
                    body = %preview,
                    "Planner HTTP 返回非成功状态"
                );
                return None;
            }

            let resp_json: Value = match serde_json::from_str(&raw_body) {
                Ok(v) => v,
                Err(e) => {
                    tracing::warn!(error = %e, "Planner 响应体非合法 JSON");
                    return None;
                }
            };

            let usage = extract_usage(&resp_json);
            let parsed = extract_assistant_text(&resp_json).and_then(|assistant_text| {
                let res = parse_planner_json::<T>(&assistant_text);
                if res.is_none() {
                    let preview: String = assistant_text.chars().take(200).collect();
                    tracing::warn!(preview = %preview, "Planner JSON 输出解析失败，降级忽略（仍保留费用统计）");
                }
                res
            });

            return Some(PlannerCallOutcome {
                data: parsed,
                usage,
                latency_ms: started.elapsed().as_millis() as u64,
                used_vision: use_vision,
            });
        }

        None
    };

    match tokio::time::timeout(Duration::from_secs(PLANNER_HARD_TIMEOUT_SECS), fut).await {
        Ok(res) => res,
        Err(_) => {
            tracing::warn!(
                provider = %provider_id,
                model = %model,
                timeout_s = PLANNER_HARD_TIMEOUT_SECS,
                "Planner 调用触发硬超时，放弃本次咨询并交回主控"
            );
            None
        }
    }
}

/// Detailed memory-role HTTP caller (`Dreaming`, `Learner`, `NL Memory`) reusing a shared
/// keep-alive client with per-request timeout, explicit pre-send privacy/preemption callback on
/// EVERY attempt (P0-01), zero duplicate-billing retries after HTTP 2xx (P1-01), and sanitized
/// diagnostic logging without raw response/output previews (P1-03, P2-02).
#[allow(clippy::too_many_arguments)]
pub async fn execute_text_role_call_detailed<T, F>(
    cfg: &AppConfig,
    role: &'static str,
    system_prompt: &str,
    user_text: &str,
    max_tokens: u32,
    timeout_secs: u64,
    privacy_shield: Option<&Arc<AtomicBool>>,
    should_abort: F,
) -> Result<PlannerCallOutcome<T>, TextRoleError>
where
    T: DeserializeOwned,
    F: Fn() -> Option<TextRoleError>,
{
    const CONNECT_TIMEOUT_SECS: u64 = 10;

    let check_pre_send = || -> Result<(), TextRoleError> {
        if privacy_shield.is_some_and(|f| f.load(Ordering::Acquire)) {
            return Err(TextRoleError::PrivacyShielded);
        }
        if let Some(abort_err) = should_abort() {
            return Err(abort_err);
        }
        Ok(())
    };

    check_pre_send()?;
    let provider = validate_planner_provider(cfg)?;
    let model = cfg.planner_model.trim().to_string();
    let base = provider.api_base.trim().trim_end_matches('/').to_string();
    let url = format!("{base}/chat/completions");
    let api_key = provider.api_key.trim().to_string();
    let provider_id = provider.id.clone();

    let started = Instant::now();
    let deadline = started + Duration::from_secs(timeout_secs);
    let client = text_role_http_client();
    let body = build_planner_request_body(
        &provider_id,
        &model,
        system_prompt,
        user_text,
        None,
        max_tokens,
    );

    let fut = async {
        for attempt in 0..2 {
            // P0-01: verify privacy shield, privacy epoch, task preemption, and budget BEFORE every attempt!
            if let Err(abort_err) = check_pre_send() {
                tracing::info!(
                    role = role,
                    provider = %provider_id,
                    attempt = attempt + 1,
                    reason = abort_err.kind_label(),
                    "记忆角色发送前命中隐私或抢占栅栏，中止请求"
                );
                return Err(abort_err);
            }
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.as_millis() < 500 {
                return Err(TextRoleError::Timeout {
                    timeout_secs,
                    elapsed_ms: started.elapsed().as_millis() as u64,
                });
            }

            let attempt_started = Instant::now();
            let mut req = client.post(&url).timeout(remaining).json(&body);
            if !api_key.is_empty() {
                req = req.bearer_auth(&api_key);
            }

            let resp = match req.send().await {
                Ok(r) => r,
                Err(e) => {
                    let elapsed_ms = started.elapsed().as_millis() as u64;
                    let attempt_ms = attempt_started.elapsed().as_millis() as u64;
                    let diag = describe_reqwest_error(&e);
                    // P2-02: distinguish connect timeout vs full inference timeout accurately
                    let err = if e.is_connect() && e.is_timeout() {
                        TextRoleError::ConnectTimeout {
                            connect_timeout_secs: CONNECT_TIMEOUT_SECS,
                            elapsed_ms,
                        }
                    } else if e.is_timeout() {
                        if attempt_ms < (remaining.as_millis() as u64).saturating_sub(2500)
                            && attempt_ms <= (CONNECT_TIMEOUT_SECS * 1000).saturating_add(1500)
                        {
                            TextRoleError::ConnectTimeout {
                                connect_timeout_secs: CONNECT_TIMEOUT_SECS,
                                elapsed_ms,
                            }
                        } else {
                            TextRoleError::Timeout {
                                timeout_secs,
                                elapsed_ms,
                            }
                        }
                    } else if e.is_connect() {
                        TextRoleError::ConnectFailed { elapsed_ms }
                    } else {
                        TextRoleError::Network { elapsed_ms }
                    };
                    tracing::warn!(
                        role = role,
                        provider = %provider_id,
                        model = %model,
                        attempt = attempt + 1,
                        elapsed_ms = elapsed_ms,
                        timeout_s = timeout_secs,
                        error_kind = err.kind_label(),
                        detail = %diag,
                        "记忆角色 HTTP 请求失败"
                    );
                    if attempt == 0
                        && err.is_transient_retryable()
                        && deadline.saturating_duration_since(Instant::now()) >= Duration::from_secs(8)
                    {
                        // Re-check privacy & preemption immediately before sleeping for backoff
                        check_pre_send()?;
                        tracing::info!(
                            role = role,
                            provider = %provider_id,
                            model = %model,
                            "建连阶段瞬时失败，600ms 后重试 1 次"
                        );
                        tokio::time::sleep(Duration::from_millis(600)).await;
                        continue;
                    }
                    return Err(err);
                }
            };

            let status = resp.status();
            let status_code = status.as_u16();

            // P1-01: inspect HTTP status BEFORE reading body so 401/403/400/429 are ALWAYS classified
            // accurately even if the body stream drops, and HTTP 2xx body read failure NEVER retries!
            if !status.is_success() {
                let raw_body = resp.text().await.unwrap_or_default();
                let err = classify_http_status_error(status_code, &raw_body);
                let safe_code = extract_safe_provider_error_code(&raw_body);
                tracing::warn!(
                    role = role,
                    provider = %provider_id,
                    model = %model,
                    attempt = attempt + 1,
                    status = status_code,
                    elapsed_ms = started.elapsed().as_millis() as u64,
                    error_kind = err.kind_label(),
                    safe_code = %safe_code,
                    body_len = raw_body.len(),
                    "记忆角色 HTTP 返回非成功状态"
                );
                if attempt == 0
                    && err.is_transient_retryable()
                    && deadline.saturating_duration_since(Instant::now()) >= Duration::from_secs(8)
                {
                    // Re-check privacy & preemption immediately before sleeping for backoff
                    check_pre_send()?;
                    tracing::info!(
                        role = role,
                        provider = %provider_id,
                        status = status_code,
                        "服务端临时异常，600ms 后重试 1 次"
                    );
                    tokio::time::sleep(Duration::from_millis(600)).await;
                    continue;
                }
                return Err(err);
            }

            // HTTP 2xx received: server already accepted/ran inference -> NEVER auto-retry on body read drop!
            let raw_body = match resp.text().await {
                Ok(t) => t,
                Err(e) => {
                    let elapsed_ms = started.elapsed().as_millis() as u64;
                    let diag = describe_reqwest_error(&e);
                    let err = if e.is_timeout() {
                        TextRoleError::Timeout {
                            timeout_secs,
                            elapsed_ms,
                        }
                    } else {
                        TextRoleError::ResponseReadFailed {
                            status: status_code,
                            elapsed_ms,
                        }
                    };
                    tracing::warn!(
                        role = role,
                        provider = %provider_id,
                        model = %model,
                        attempt = attempt + 1,
                        status = status_code,
                        elapsed_ms = elapsed_ms,
                        error_kind = err.kind_label(),
                        detail = %diag,
                        "记忆角色 HTTP 2xx 读取响应体中断（避免重复计费，不重试）"
                    );
                    return Err(err);
                }
            };

            let resp_json: Value = serde_json::from_str(&raw_body).map_err(|_| {
                tracing::warn!(
                    role = role,
                    provider = %provider_id,
                    model = %model,
                    body_len = raw_body.len(),
                    elapsed_ms = started.elapsed().as_millis() as u64,
                    "记忆角色响应体非合法 JSON"
                );
                TextRoleError::InvalidJson
            })?;

            let usage = extract_usage(&resp_json);
            let finish_reason = sanitize_finish_reason(
                resp_json
                    .get("choices")
                    .and_then(|c| c.as_array())
                    .and_then(|a| a.first())
                    .and_then(|c| c.get("finish_reason"))
                    .and_then(|r| r.as_str()),
            );
            let parsed = extract_assistant_text(&resp_json).and_then(|txt| {
                let res = parse_planner_json::<T>(&txt);
                if res.is_none() {
                    // P1-03: log metadata ONLY (finish_reason + length), NEVER raw model text preview!
                    tracing::warn!(
                        role = role,
                        provider = %provider_id,
                        model = %model,
                        finish_reason = %finish_reason,
                        content_len = txt.len(),
                        elapsed_ms = started.elapsed().as_millis() as u64,
                        "记忆角色 JSON 解析失败（仍保留费用统计）"
                    );
                }
                res
            });
            tracing::info!(
                role = role,
                provider = %provider_id,
                model = %model,
                latency_ms = started.elapsed().as_millis() as u64,
                parsed_ok = parsed.is_some(),
                finish_reason = %finish_reason,
                "记忆角色 HTTP 调用完成"
            );
            return Ok(PlannerCallOutcome {
                data: parsed,
                usage,
                latency_ms: started.elapsed().as_millis() as u64,
                used_vision: false,
            });
        }

        Err(TextRoleError::Timeout {
            timeout_secs,
            elapsed_ms: started.elapsed().as_millis() as u64,
        })
    };

    // Outer safety ceiling slightly above `timeout_secs` so reqwest's own timeout fires cleanly first.
    match tokio::time::timeout(Duration::from_secs(timeout_secs.saturating_add(2)), fut).await {
        Ok(res) => res,
        Err(_) => {
            let elapsed_ms = started.elapsed().as_millis() as u64;
            tracing::warn!(
                role = role,
                provider = %provider_id,
                model = %model,
                timeout_s = timeout_secs,
                elapsed_ms = elapsed_ms,
                "记忆角色调用触发外层硬超时"
            );
            Err(TextRoleError::Timeout {
                timeout_secs,
                elapsed_ms,
            })
        }
    }
}

/// Backward-compatible wrapper returning `Option<PlannerCallOutcome<T>>`.
pub async fn execute_text_role_call<T: DeserializeOwned>(
    cfg: &AppConfig,
    system_prompt: &str,
    user_text: &str,
    max_tokens: u32,
    timeout_secs: u64,
    privacy_shield: Option<&Arc<AtomicBool>>,
) -> Option<PlannerCallOutcome<T>> {
    execute_text_role_call_detailed(
        cfg,
        "text_role",
        system_prompt,
        user_text,
        max_tokens,
        timeout_secs,
        privacy_shield,
        || None,
    )
    .await
    .ok()
}

fn format_context_block(ctx: &PlannerContext) -> String {
    let mut text = String::new();
    text.push_str(&format!("【任务目标】\n{}\n", ctx.goal.trim()));
    if !ctx.steer_history.trim().is_empty() {
        text.push_str(&format!("\n【用户中途纠偏】\n{}\n", ctx.steer_history.trim()));
    }
    if !ctx.foreground_exe.is_empty() || !ctx.foreground_title.is_empty() {
        text.push_str(&format!(
            "\n【当前前台窗口】\n进程: {} | 标题: {}\n",
            ctx.foreground_exe, ctx.foreground_title
        ));
    }
    if !ctx.scratchpad.trim().is_empty() {
        text.push_str(&format!("\n【本局短期工作笔记】\n{}\n", ctx.scratchpad.trim()));
    }
    if !ctx.recent_steps.trim().is_empty() {
        text.push_str(&format!("\n【近几步执行摘要】\n{}\n", ctx.recent_steps.trim()));
    }
    if !ctx.question_or_reason.trim().is_empty() {
        text.push_str(&format!(
            "\n【本次咨询/触发原因】\n{}\n",
            ctx.question_or_reason.trim()
        ));
    }
    text
}

/// On-demand Planner consultation for complex task decomposition or stagnation recovery.
pub async fn consult_planner(
    cfg: &AppConfig,
    ctx: &PlannerContext,
    privacy_shield: Option<&Arc<AtomicBool>>,
) -> Option<PlannerCallOutcome<PlannerAdvice>> {
    let system_prompt = "你是 LiteSkydive 的按需桌面任务规划顾问（Planner）。\n\
         要求：\n\
         1. 只输出一个合法 JSON 对象，不要输出任何额外解释或思考过程。\n\
         2. 给出简洁、可执行、不依赖死像素坐标的下一步策略（优先使用快捷键、清晰入口或局部放大）。\n\
         3. JSON 格式严格如下：\n\
         {\"diagnosis\":\"简短诊断当前卡点或要点\",\"advice\":\"一句话核心建议\",\"nextSteps\":[\"步骤1\",\"步骤2\"],\"shouldAskUser\":false}";

    let mut user_text = format_context_block(ctx);
    if !ctx.memory_context.trim().is_empty() {
        user_text.push_str(&format!("\n{}\n", ctx.memory_context.trim()));
    }
    execute_planner_call::<PlannerAdvice>(
        cfg,
        system_prompt,
        &user_text,
        ctx.screenshot_jpeg_b64.as_deref(),
        privacy_shield,
    )
    .await
}

/// On-demand Planner verification of a controller's `finish(status="completed")` claim.
pub async fn verify_completion(
    cfg: &AppConfig,
    ctx: &PlannerContext,
    claimed_summary: &str,
    privacy_shield: Option<&Arc<AtomicBool>>,
) -> Option<PlannerCallOutcome<VerifyResult>> {
    let system_prompt = "你是 LiteSkydive 的任务完成核验器（Verifier）。\n\
         请根据任务目标、近期执行记录和当前最新桌面截图，客观判断任务是否真实完成。\n\
         规则：\n\
         1. 只输出一个合法 JSON 对象，不要输出额外文本。\n\
         2. verdict 只能是以下 5 个值之一：\n\
            - \"completed\"：最新画面与记录明确证明目标已达成；\n\
            - \"incomplete\"：明显还有未完成的步骤、输入未提交或结果与目标不符；\n\
            - \"stale_screen\"：画面仍处于加载中/动画未稳态，无法确认最终结果；\n\
            - \"insufficient_evidence\"：当前画面信息不足以证实已完成（例如结果被遮挡或未显示）；\n\
            - \"needs_user\"：涉及登录/验证码/主观偏好/人工确认，应由用户拍板。\n\
         3. JSON 格式严格如下：\n\
         {\"verdict\":\"completed\",\"reason\":\"简短中文理由\"}";

    let mut user_text = format_context_block(ctx);
    user_text.push_str(&format!(
        "\n【视觉主控声称的完成总结】\n{}\n请核验是否真的已完成并输出 JSON。",
        claimed_summary.trim()
    ));

    execute_planner_call::<VerifyResult>(
        cfg,
        system_prompt,
        &user_text,
        ctx.screenshot_jpeg_b64.as_deref(),
        privacy_shield,
    )
    .await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn extracts_json_from_markdown_code_fence_and_think_tags() {
        let fenced = "好的，分析如下：\n```json\n{\"verdict\": \"incomplete\", \"reason\": \"输入框尚未按回车提交\"}\n```\n请继续。";
        let res: VerifyResult = parse_planner_json(fenced).expect("parse fenced json");
        assert_eq!(res.verdict, VerifyVerdict::Incomplete);
        assert!(res.reason.contains("尚未按回车"));

        let with_think = "<think>我先想想 {这里有伪花括号}</think>\n{\"diagnosis\":\"焦点不在输入框\",\"advice\":\"先点击搜索框再输入\",\"nextSteps\":[\"点击顶部搜索框\",\"输入关键词并回车\"],\"shouldAskUser\":false}";
        let adv: PlannerAdvice = parse_planner_json(with_think).expect("parse after think tag");
        assert_eq!(adv.diagnosis, "焦点不在输入框");
        assert_eq!(adv.next_steps.len(), 2);
        assert!(!adv.should_ask_user);
    }

    #[test]
    fn handles_nested_braces_in_strings_and_returns_none_on_garbage() {
        let with_braces_in_str = "```json\n{\"verdict\":\"completed\",\"reason\":\"已输出 {ok} 结果\"}\n```";
        let res: VerifyResult = parse_planner_json(with_braces_in_str).expect("parse nested brace string");
        assert_eq!(res.verdict, VerifyVerdict::Completed);
        assert_eq!(res.reason, "已输出 {ok} 结果");

        // Invalid / non-JSON responses must return None cleanly without panicking
        assert!(parse_planner_json::<VerifyResult>("抱歉，我无法判断。").is_none());
        assert!(parse_planner_json::<VerifyResult>("{\"verdict\":\"unknown_state\"}").is_none());
        assert!(parse_planner_json::<PlannerAdvice>("{broken json").is_none());
        // P2-04: unclosed <think> hypothesis must NOT be parsed as final verdict
        let unclosed_think = "<think>先假设完成：{\"verdict\":\"completed\",\"reason\":\"初步假设\"} 还要再确认";
        assert!(parse_planner_json::<VerifyResult>(unclosed_think).is_none());
    }

    #[test]
    fn vision_heuristic_identifies_text_only_and_multimodal_models() {
        assert!(!model_supports_vision("deepseek", "deepseek-chat"));
        assert!(!model_supports_vision("deepseek", "deepseek-reasoner"));
        assert!(!model_supports_vision("openai", "o1-mini"));
        assert!(!model_supports_vision("zhipu", "glm-4-flash"));
        assert!(!model_supports_vision("bailian", "qwen-max"));

        assert!(model_supports_vision("zhipu", "glm-4v-plus"));
        assert!(model_supports_vision("bailian", "qwen-vl-max"));
        assert!(model_supports_vision("openai", "gpt-4o-mini"));
        assert!(model_supports_vision("minimax", "MiniMax-M4"));
    }

    #[test]
    fn builds_multimodal_and_text_only_payloads_with_provider_specific_params() {
        // Multimodal + bailian -> image_url array + enable_thinking: false
        let bailian_body = build_planner_request_body(
            "bailian",
            "qwen-vl-max",
            "sys",
            "user prompt",
            Some("AAAA"),
            512,
        );
        assert_eq!(bailian_body["enable_thinking"], json!(false));
        assert!(bailian_body.get("reasoning_effort").is_none());
        assert_eq!(bailian_body["max_tokens"], json!(512));
        let content_arr = bailian_body["messages"][1]["content"].as_array().unwrap();
        assert_eq!(content_arr.len(), 2);
        assert_eq!(content_arr[0]["type"], "text");
        assert_eq!(content_arr[1]["type"], "image_url");
        assert_eq!(
            content_arr[1]["image_url"]["url"],
            "data:image/jpeg;base64,AAAA"
        );

        // Text-only + openai -> plain string content + reasoning_effort: "low"
        let openai_body = build_planner_request_body(
            "openai",
            "o1-mini",
            "sys",
            "user prompt",
            None,
            450,
        );
        assert_eq!(openai_body["reasoning_effort"], json!("low"));
        assert!(openai_body.get("enable_thinking").is_none());
        assert_eq!(openai_body["messages"][1]["content"], json!("user prompt"));

        // MiniMax -> neither enable_thinking nor reasoning_effort (prevent HTTP 400)
        let mm_body = build_planner_request_body(
            "minimax",
            "MiniMax-M4",
            "sys",
            "user prompt",
            None,
            512,
        );
        assert!(mm_body.get("enable_thinking").is_none());
        assert!(mm_body.get("reasoning_effort").is_none());
    }

    #[test]
    fn detects_400_vision_unsupported_errors() {
        assert!(is_vision_unsupported_error(
            400,
            r#"{"error":{"message":"This model does not support image_url modality"}}"#
        ));
        assert!(is_vision_unsupported_error(
            400,
            r#"{"error":{"message":"messages[1].content must be a string"}}"#
        ));
        assert!(!is_vision_unsupported_error(500, "image server error"));
        assert!(!is_vision_unsupported_error(400, "invalid api key"));
        // P2-02: unrelated parameter error must NOT trigger vision fallback
        assert!(!is_vision_unsupported_error(
            400,
            r#"{"error":{"message":"This model does not support parameter reasoning_effort"}}"#
        ));
    }

    #[test]
    fn classifies_http_status_errors_and_formats_clear_user_messages() {
        let auth = classify_http_status_error(
            401,
            r#"{"error":{"code":"invalid_api_key","message":"Invalid API key sk-secret12345"}}"#,
        );
        assert!(matches!(auth, TextRoleError::Auth { status: 401, .. }));
        assert!(!auth.is_transient_retryable());
        assert!(auth.user_message("MiniMax-M4").contains("鉴权失败"));
        assert!(!auth.user_message("MiniMax-M4").contains("sk-secret"));

        let cfg_err = classify_http_status_error(
            400,
            r#"{"error":{"code":"model_not_found","message":"unknown model 'MiniMax-M4-Highspeed'"}}"#,
        );
        assert!(matches!(
            cfg_err,
            TextRoleError::ModelConfig { status: 400, ref safe_code } if safe_code == "model_not_found"
        ));
        assert!(!cfg_err.is_transient_retryable());
        assert!(cfg_err.user_message("MiniMax-M4").contains("model_not_found"));

        let rate = classify_http_status_error(429, r#"{"error":{"code":"rate_limit"}}"#);
        assert!(matches!(rate, TextRoleError::RateLimited { status: 429, .. }));
        assert!(!rate.is_transient_retryable());
        assert!(rate.user_message("MiniMax-M4").contains("限流"));

        let srv = classify_http_status_error(503, "service unavailable");
        assert!(matches!(srv, TextRoleError::ServerError { status: 503, .. }));
        assert!(srv.is_transient_retryable());

        let conn_to = TextRoleError::ConnectTimeout {
            connect_timeout_secs: 10,
            elapsed_ms: 10_050,
        };
        assert!(conn_to.is_transient_retryable());
        assert!(conn_to.user_message("MiniMax-M4").contains("连接规划模型接口超时"));

        let timeout = TextRoleError::Timeout {
            timeout_secs: 45,
            elapsed_ms: 45_010,
        };
        assert!(!timeout.is_transient_retryable());
        assert!(timeout.user_message("MiniMax-M4").contains("推理响应超时"));
        assert!(timeout.user_message("MiniMax-M4").contains("45"));

        let conn_fail = TextRoleError::ConnectFailed { elapsed_ms: 300 };
        assert!(conn_fail.is_transient_retryable());
        assert!(conn_fail.user_message("MiniMax-M4").contains("网络"));

        // P1-01: HTTP 2xx body-read interruption MUST NOT auto-retry (avoid duplicate billing!)
        let body_drop = TextRoleError::ResponseReadFailed {
            status: 200,
            elapsed_ms: 1200,
        };
        assert!(!body_drop.is_transient_retryable());
        assert!(body_drop.user_message("MiniMax-M4").contains("避免重复计费"));

        let net = TextRoleError::Network { elapsed_ms: 300 };
        assert!(!net.is_transient_retryable());
    }

    #[test]
    fn diagnostic_and_error_helpers_never_leak_secrets_or_raw_echo() {
        // R06: URL userinfo, URL path secrets, query api_key, Bearer token, quoted sk- key,
        // pure ASCII secret error codes, and untrusted finish_reason values
        let raw_diag = r#"error sending request for url (https://alice:topsecret@api.example.com/v1/sk-pathsecret123456/chat?api_key=sk-leak999#frag) Bearer tok_live_8888 "sk-secretkey123456""#;
        let scrubbed = sanitize_diagnostic_text(raw_diag, 220);
        assert!(!scrubbed.contains("topsecret"));
        assert!(!scrubbed.contains("alice:"));
        assert!(!scrubbed.contains("sk-pathsecret123456"));
        assert!(!scrubbed.contains("sk-leak999"));
        assert!(!scrubbed.contains("tok_live_8888"));
        assert!(!scrubbed.contains("sk-secretkey123456"));
        assert!(scrubbed.contains("https://api.example.com/v1/<redacted>/chat"));

        // Provider error body echoing user preference OR pure ASCII secret token in `code` MUST be rejected
        let echo_body = r#"{"error":{"code":"invalid key sk-abc123","message":"用户偏好：默认保存到 D:\\Private\\客户名单.xlsx"}}"#;
        assert_eq!(extract_safe_provider_error_code(echo_body), "");

        let pure_secret_code = r#"{"error":{"code":"sk-test-secret-123456","message":"invalid credential"}}"#;
        assert_eq!(extract_safe_provider_error_code(pure_secret_code), "");
        let err_secret = classify_http_status_error(400, pure_secret_code);
        assert!(!err_secret.user_message("MiniMax-M4").contains("sk-test-secret"));

        assert_eq!(
            extract_safe_provider_error_code(r#"{"error":{"code":"ghp_AbCdEf1234567890"}}"#),
            ""
        );
        assert_eq!(
            extract_safe_provider_error_code(r#"{"error":{"code":"eyJhbGciOiJIUzI1NiJ9"}}"#),
            ""
        );
        // Legitimate machine error codes still pass cleanly
        assert_eq!(
            extract_safe_provider_error_code(r#"{"error":{"code":"invalid_api_key"}}"#),
            "invalid_api_key"
        );
        assert_eq!(
            extract_safe_provider_error_code(r#"{"base_resp":{"status_code":1004}}"#),
            "1004"
        );

        // finish_reason allow-list rejects arbitrary provider strings
        assert_eq!(sanitize_finish_reason(Some("stop")), "stop");
        assert_eq!(sanitize_finish_reason(Some("LENGTH")), "length");
        assert_eq!(sanitize_finish_reason(Some("sk-secret-echo")), "unknown");
        assert_eq!(sanitize_finish_reason(None), "unknown");
    }

    fn make_mock_planner_config(port: u16) -> AppConfig {
        let mut cfg = AppConfig::default();
        cfg.planner_enabled = true;
        cfg.planner_provider = "minimax".to_string();
        cfg.planner_model = "MiniMax-M4".to_string();
        if let Some(p) = cfg.providers.iter_mut().find(|p| p.id == "minimax") {
            p.api_base = format!("http://127.0.0.1:{port}/v1");
            p.api_key = "sk-test-local-mock".to_string();
        }
        cfg
    }

    async fn spawn_mock_http_server(
        responses: Vec<Vec<u8>>,
        on_hit: Option<Arc<dyn Fn(usize) + Send + Sync>>,
    ) -> (u16, Arc<std::sync::atomic::AtomicUsize>) {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let hits = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let hits_clone = hits.clone();
        tokio::spawn(async move {
            for raw_resp in responses {
                let Ok((mut sock, _)) = listener.accept().await else {
                    break;
                };
                let hit_idx = hits_clone.fetch_add(1, Ordering::SeqCst) + 1;
                let mut buf = [0u8; 4096];
                let _ = sock.read(&mut buf).await;
                if let Some(ref cb) = on_hit {
                    cb(hit_idx);
                }
                let _ = sock.write_all(&raw_resp).await;
                let _ = sock.shutdown().await;
            }
        });
        (port, hits)
    }

    #[tokio::test]
    async fn retry_aborts_when_privacy_epoch_changes_even_if_shield_turned_back_off() {
        // R01: 503 on attempt 1 + privacy shield briefly toggled on->off (epoch bumped) MID-BACKOFF
        // (150ms after 503 is sent, while execute_text_role_call_detailed is sleeping its 600ms retry backoff!)
        let privacy_epoch = Arc::new(std::sync::atomic::AtomicU64::new(1));
        let epoch_cb = privacy_epoch.clone();
        let (port, hits) = spawn_mock_http_server(
            vec![
                b"HTTP/1.1 503 Service Unavailable\r\nContent-Length: 2\r\nConnection: close\r\n\r\n{}".to_vec(),
                b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\n{}".to_vec(),
            ],
            Some(Arc::new(move |_| {
                let ec = epoch_cb.clone();
                tokio::spawn(async move {
                    tokio::time::sleep(Duration::from_millis(150)).await;
                    ec.fetch_add(1, Ordering::SeqCst);
                });
            })),
        )
        .await;

        let cfg = make_mock_planner_config(port);
        let shield = Arc::new(AtomicBool::new(false)); // already turned back OFF!
        let res = execute_text_role_call_detailed::<VerifyResult, _>(
            &cfg,
            "dreaming_test",
            "sys",
            "usr",
            256,
            15,
            Some(&shield),
            || {
                if privacy_epoch.load(Ordering::SeqCst) != 1 {
                    Some(TextRoleError::PrivacyShielded)
                } else {
                    None
                }
            },
        )
        .await;

        assert_eq!(res.unwrap_err(), TextRoleError::PrivacyShielded);
        assert_eq!(hits.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn retry_aborts_when_preempted_during_attempt_or_backoff() {
        // R02: 503 on attempt 1 + task preemption triggered before attempt 2
        let preempted = Arc::new(AtomicBool::new(false));
        let p_cb = preempted.clone();
        let (port, hits) = spawn_mock_http_server(
            vec![
                b"HTTP/1.1 503 Service Unavailable\r\nContent-Length: 2\r\nConnection: close\r\n\r\n{}".to_vec(),
                b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\n{}".to_vec(),
            ],
            Some(Arc::new(move |_| {
                p_cb.store(true, Ordering::SeqCst);
            })),
        )
        .await;

        let cfg = make_mock_planner_config(port);
        let res = execute_text_role_call_detailed::<VerifyResult, _>(
            &cfg,
            "dreaming_test",
            "sys",
            "usr",
            256,
            15,
            None,
            || {
                if preempted.load(Ordering::SeqCst) {
                    Some(TextRoleError::Preempted)
                } else {
                    None
                }
            },
        )
        .await;

        assert_eq!(res.unwrap_err(), TextRoleError::Preempted);
        assert_eq!(hits.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn budget_exceeded_aborts_before_sending_any_http_request() {
        // P1-01: when daily budget is already exhausted, 0 HTTP requests are sent
        let (port, hits) = spawn_mock_http_server(
            vec![b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\n{}".to_vec()],
            None,
        )
        .await;

        let cfg = make_mock_planner_config(port);
        let res = execute_text_role_call_detailed::<VerifyResult, _>(
            &cfg,
            "nl_memory",
            "sys",
            "usr",
            256,
            15,
            None,
            || Some(TextRoleError::BudgetExceeded),
        )
        .await;

        assert_eq!(res.unwrap_err(), TextRoleError::BudgetExceeded);
        assert_eq!(hits.load(Ordering::SeqCst), 0);
    }

    #[tokio::test]
    async fn http_200_truncated_body_never_retries_to_prevent_duplicate_billing() {
        // R03: HTTP 200 header with Content-Length: 500, truncated body then EOF -> 1 hit, NO retry!
        let (port, hits) = spawn_mock_http_server(
            vec![
                b"HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: 500\r\nConnection: close\r\n\r\n{\"choices\":[".to_vec(),
                b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\n{}".to_vec(),
            ],
            None,
        )
        .await;

        let cfg = make_mock_planner_config(port);
        let res = execute_text_role_call_detailed::<VerifyResult, _>(
            &cfg,
            "dreaming_test",
            "sys",
            "usr",
            256,
            15,
            None,
            || None,
        )
        .await;

        assert!(matches!(
            res.unwrap_err(),
            TextRoleError::ResponseReadFailed { status: 200, .. }
        ));
        assert_eq!(hits.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn http_401_truncated_body_still_classifies_as_auth_without_retry() {
        // R04: HTTP 401 with truncated body still reports Auth and never retries
        let (port, hits) = spawn_mock_http_server(
            vec![
                b"HTTP/1.1 401 Unauthorized\r\nContent-Type: application/json\r\nContent-Length: 500\r\nConnection: close\r\n\r\n{\"error\":".to_vec(),
                b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\n{}".to_vec(),
            ],
            None,
        )
        .await;

        let cfg = make_mock_planner_config(port);
        let res = execute_text_role_call_detailed::<VerifyResult, _>(
            &cfg,
            "dreaming_test",
            "sys",
            "usr",
            256,
            15,
            None,
            || None,
        )
        .await;

        assert!(matches!(
            res.unwrap_err(),
            TextRoleError::Auth { status: 401, .. }
        ));
        assert_eq!(hits.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn valid_http_200_with_unclosed_think_preserves_usage_and_returns_none_data() {
        // R07: HTTP 200 with usage + truncated unclosed <think> retains usage for billing accuracy
        let body = r#"{"choices":[{"finish_reason":"length","message":{"content":"<think>先整理一下，内容太长被截断"}}],"usage":{"prompt_tokens":120,"completion_tokens":45}}"#;
        let resp = format!(
            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
            body.len(),
            body
        );
        let (port, hits) = spawn_mock_http_server(vec![resp.into_bytes()], None).await;

        let cfg = make_mock_planner_config(port);
        let out = execute_text_role_call_detailed::<VerifyResult, _>(
            &cfg,
            "dreaming_test",
            "sys",
            "usr",
            256,
            15,
            None,
            || None,
        )
        .await
        .expect("HTTP 200 valid JSON envelope should return Ok outcome");

        assert_eq!(hits.load(Ordering::SeqCst), 1);
        assert!(out.data.is_none());
        let usage = out.usage.expect("usage must be preserved even when JSON parsing fails");
        assert_eq!(usage.input_tokens, 120);
        assert_eq!(usage.output_tokens, 45);
    }

    #[test]
    fn validate_planner_provider_reports_specific_missing_config() {
        let mut cfg = AppConfig::default();
        cfg.planner_enabled = false;
        assert!(matches!(
            validate_planner_provider(&cfg),
            Err(TextRoleError::NotConfigured(_))
        ));

        cfg.planner_enabled = true;
        cfg.planner_model = "   ".to_string();
        assert!(matches!(
            validate_planner_provider(&cfg),
            Err(TextRoleError::NotConfigured(_))
        ));

        cfg.planner_model = "MiniMax-M4".to_string();
        // Default minimax provider has empty api_key
        let err = validate_planner_provider(&cfg).unwrap_err();
        assert!(err.user_message("MiniMax-M4").contains("API Key"));

        if let Some(p) = cfg.providers.iter_mut().find(|p| p.id == "minimax") {
            p.api_key = "sk-test".to_string();
        }
        assert!(validate_planner_provider(&cfg).is_ok());
    }
}
