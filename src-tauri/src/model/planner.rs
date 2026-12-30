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
/// timeouts, network/TLS issues, auth failures, invalid model configs, rate limits, and bad JSON.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TextRoleError {
    PrivacyShielded,
    NotConfigured(String),
    Timeout { timeout_secs: u64, elapsed_ms: u64 },
    Network { detail: String, elapsed_ms: u64 },
    Auth { status: u16, detail: String },
    ModelConfig { status: u16, detail: String },
    RateLimited { status: u16, detail: String },
    ServerError { status: u16, detail: String },
    InvalidJson { detail: String },
}

impl TextRoleError {
    /// Returns whether a single transient backoff retry is safe and useful.
    /// NEVER retries auth/config errors, privacy blocks, or full-budget timeouts.
    pub fn is_transient_retryable(&self) -> bool {
        matches!(self, TextRoleError::Network { .. } | TextRoleError::ServerError { .. })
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
            TextRoleError::PrivacyShielded => "隐私遮蔽已开启，已中止记忆整理".to_string(),
            TextRoleError::NotConfigured(msg) => msg.clone(),
            TextRoleError::Timeout { timeout_secs, .. } => format!(
                "规划模型（{model_label}）响应超时（超过 {timeout_secs} 秒），已有记忆已保留，请重试或在「模型与接口」换用响应更快的规划模型"
            ),
            TextRoleError::Network { .. } => {
                "无法连接到规划模型接口（网络、TLS 或代理异常），已有记忆已保留，请检查网络连接或接口地址后重试".to_string()
            }
            TextRoleError::Auth { status, .. } => format!(
                "规划模型鉴权失败（HTTP {status}），请检查「模型与接口」中对应服务商的 API Key 是否有效"
            ),
            TextRoleError::ModelConfig { status, detail } => {
                if detail.is_empty() {
                    format!("规划模型配置或参数错误（HTTP {status}），请检查模型名称与接口地址")
                } else {
                    format!("规划模型配置错误（HTTP {status}）：{detail}，请检查「模型与接口」配置")
                }
            }
            TextRoleError::RateLimited { status, .. } => format!(
                "规划模型触发限流或配额不足（HTTP {status}），已有记忆已保留，请稍后重试"
            ),
            TextRoleError::ServerError { status, .. } => format!(
                "规划模型服务商暂时异常（HTTP {status}），已有记忆已保留，请稍后重试"
            ),
            TextRoleError::InvalidJson { .. } => format!(
                "规划模型（{model_label}）返回格式无法解析（可能因思考过程过长被截断），已有记忆已保留，请重试"
            ),
        }
    }
}

/// Formats full `reqwest::Error` diagnostic tags & underlying cause chain so logs never hide
/// timeouts or DNS/TLS root causes behind the opaque `error sending request for url (...)` string.
pub fn describe_reqwest_error(err: &reqwest::Error) -> String {
    use std::error::Error as StdError;
    let mut causes = Vec::new();
    let mut cur: Option<&(dyn StdError + 'static)> = err.source();
    while let Some(src) = cur {
        let s = src.to_string();
        if !s.is_empty() && causes.last().map(|p: &String| p != &s).unwrap_or(true) {
            causes.push(s);
        }
        cur = src.source();
    }
    let cause_str = if causes.is_empty() {
        err.to_string()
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

/// Extracts a concise human-readable error message from a provider JSON error response if present.
fn extract_provider_error_detail(raw_body: &str) -> String {
    if let Ok(v) = serde_json::from_str::<Value>(raw_body) {
        if let Some(msg) = v
            .get("error")
            .and_then(|e| e.get("message"))
            .and_then(|m| m.as_str())
            .or_else(|| v.get("message").and_then(|m| m.as_str()))
            .or_else(|| v.get("base_resp").and_then(|b| b.get("status_msg")).and_then(|m| m.as_str()))
        {
            let trimmed = msg.trim();
            if !trimmed.is_empty() {
                return trimmed.chars().take(120).collect();
            }
        }
    }
    raw_body.trim().chars().take(120).collect()
}

/// Classifies non-2xx HTTP responses into structured `TextRoleError` variants.
pub fn classify_http_status_error(status: u16, raw_body: &str) -> TextRoleError {
    let detail = extract_provider_error_detail(raw_body);
    match status {
        401 | 403 => TextRoleError::Auth { status, detail },
        402 | 429 => TextRoleError::RateLimited { status, detail },
        500..=599 => TextRoleError::ServerError { status, detail },
        _ => TextRoleError::ModelConfig { status, detail },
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
/// keep-alive client with per-request timeout, 1x transient network/5xx retry, explicit privacy
/// checks before every attempt, and rich categorized `TextRoleError` diagnostics.
pub async fn execute_text_role_call_detailed<T: DeserializeOwned>(
    cfg: &AppConfig,
    system_prompt: &str,
    user_text: &str,
    max_tokens: u32,
    timeout_secs: u64,
    privacy_shield: Option<&Arc<AtomicBool>>,
) -> Result<PlannerCallOutcome<T>, TextRoleError> {
    if privacy_shield.is_some_and(|f| f.load(Ordering::Acquire)) {
        return Err(TextRoleError::PrivacyShielded);
    }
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
            if privacy_shield.is_some_and(|f| f.load(Ordering::Acquire)) {
                tracing::info!(provider = %provider_id, "记忆角色发送前检测到隐私遮蔽开启，中止请求");
                return Err(TextRoleError::PrivacyShielded);
            }
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.as_millis() < 500 {
                return Err(TextRoleError::Timeout {
                    timeout_secs,
                    elapsed_ms: started.elapsed().as_millis() as u64,
                });
            }

            let mut req = client.post(&url).timeout(remaining).json(&body);
            if !api_key.is_empty() {
                req = req.bearer_auth(&api_key);
            }

            let resp = match req.send().await {
                Ok(r) => r,
                Err(e) => {
                    let elapsed_ms = started.elapsed().as_millis() as u64;
                    let diag = describe_reqwest_error(&e);
                    tracing::warn!(
                        provider = %provider_id,
                        model = %model,
                        attempt = attempt + 1,
                        elapsed_ms = elapsed_ms,
                        timeout_s = timeout_secs,
                        detail = %diag,
                        "记忆角色 HTTP 请求失败"
                    );
                    let err = if e.is_timeout() {
                        TextRoleError::Timeout {
                            timeout_secs,
                            elapsed_ms,
                        }
                    } else {
                        TextRoleError::Network {
                            detail: diag,
                            elapsed_ms,
                        }
                    };
                    if attempt == 0
                        && err.is_transient_retryable()
                        && deadline.saturating_duration_since(Instant::now()) >= Duration::from_secs(8)
                    {
                        tracing::info!(provider = %provider_id, model = %model, "检测到瞬时网络异常，600ms 后重试记忆角色请求 1 次");
                        tokio::time::sleep(Duration::from_millis(600)).await;
                        continue;
                    }
                    return Err(err);
                }
            };

            let status = resp.status();
            let raw_body = match resp.text().await {
                Ok(t) => t,
                Err(e) => {
                    let elapsed_ms = started.elapsed().as_millis() as u64;
                    let diag = describe_reqwest_error(&e);
                    tracing::warn!(
                        provider = %provider_id,
                        model = %model,
                        attempt = attempt + 1,
                        elapsed_ms = elapsed_ms,
                        detail = %diag,
                        "记忆角色读取响应体失败"
                    );
                    let err = if e.is_timeout() {
                        TextRoleError::Timeout {
                            timeout_secs,
                            elapsed_ms,
                        }
                    } else {
                        TextRoleError::Network {
                            detail: diag,
                            elapsed_ms,
                        }
                    };
                    if attempt == 0
                        && err.is_transient_retryable()
                        && deadline.saturating_duration_since(Instant::now()) >= Duration::from_secs(8)
                    {
                        tokio::time::sleep(Duration::from_millis(600)).await;
                        continue;
                    }
                    return Err(err);
                }
            };

            if !status.is_success() {
                let preview: String = raw_body.chars().take(240).collect();
                tracing::warn!(
                    provider = %provider_id,
                    model = %model,
                    attempt = attempt + 1,
                    status = status.as_u16(),
                    elapsed_ms = started.elapsed().as_millis() as u64,
                    body = %preview,
                    "记忆角色 HTTP 返回非成功状态"
                );
                let err = classify_http_status_error(status.as_u16(), &raw_body);
                if attempt == 0
                    && err.is_transient_retryable()
                    && deadline.saturating_duration_since(Instant::now()) >= Duration::from_secs(8)
                {
                    tracing::info!(provider = %provider_id, status = status.as_u16(), "服务端临时异常，600ms 后重试记忆角色请求 1 次");
                    tokio::time::sleep(Duration::from_millis(600)).await;
                    continue;
                }
                return Err(err);
            }

            let resp_json: Value = serde_json::from_str(&raw_body).map_err(|e| {
                tracing::warn!(
                    provider = %provider_id,
                    model = %model,
                    error = %e,
                    "记忆角色响应体非合法 JSON"
                );
                TextRoleError::InvalidJson {
                    detail: format!("响应体 JSON 解析失败: {e}"),
                }
            })?;

            let usage = extract_usage(&resp_json);
            let finish_reason = resp_json
                .get("choices")
                .and_then(|c| c.as_array())
                .and_then(|a| a.first())
                .and_then(|c| c.get("finish_reason"))
                .and_then(|r| r.as_str())
                .unwrap_or("unknown");
            let parsed = extract_assistant_text(&resp_json).and_then(|txt| {
                let res = parse_planner_json::<T>(&txt);
                if res.is_none() {
                    let preview: String = txt.chars().take(240).collect();
                    tracing::warn!(
                        provider = %provider_id,
                        model = %model,
                        finish_reason = %finish_reason,
                        preview = %preview,
                        "记忆角色 JSON 解析失败（仍保留费用统计）"
                    );
                }
                res
            });
            tracing::info!(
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
        system_prompt,
        user_text,
        max_tokens,
        timeout_secs,
        privacy_shield,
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
        let auth = classify_http_status_error(401, r#"{"error":{"message":"Invalid API key"}}"#);
        assert!(matches!(auth, TextRoleError::Auth { status: 401, .. }));
        assert!(!auth.is_transient_retryable());
        assert!(auth.user_message("MiniMax-M4").contains("鉴权失败"));

        let cfg_err = classify_http_status_error(
            400,
            r#"{"error":{"message":"unknown model 'MiniMax-M4-Highspeed'"}}"#,
        );
        assert!(matches!(cfg_err, TextRoleError::ModelConfig { status: 400, .. }));
        assert!(!cfg_err.is_transient_retryable());
        assert!(cfg_err.user_message("MiniMax-M4").contains("unknown model"));

        let rate = classify_http_status_error(429, r#"{"error":{"message":"rate limit"}}"#);
        assert!(matches!(rate, TextRoleError::RateLimited { status: 429, .. }));
        assert!(!rate.is_transient_retryable());
        assert!(rate.user_message("MiniMax-M4").contains("限流"));

        let srv = classify_http_status_error(503, "service unavailable");
        assert!(matches!(srv, TextRoleError::ServerError { status: 503, .. }));
        assert!(srv.is_transient_retryable());

        let timeout = TextRoleError::Timeout {
            timeout_secs: 45,
            elapsed_ms: 45_010,
        };
        assert!(!timeout.is_transient_retryable());
        assert!(timeout.user_message("MiniMax-M4").contains("超时"));
        assert!(timeout.user_message("MiniMax-M4").contains("45"));

        let net = TextRoleError::Network {
            detail: "connect refused".to_string(),
            elapsed_ms: 300,
        };
        assert!(net.is_transient_retryable());
        assert!(net.user_message("MiniMax-M4").contains("网络"));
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
