pub mod extensions;
pub mod http_vlm;
pub mod minicpm_duplex;
pub mod planner;
pub mod qwen_realtime;
pub mod session;
pub mod tools;

use serde::{Deserialize, Serialize};
use std::time::{Duration, Instant};

use crate::config::ProviderProfile;

/// The 10 orthogonal desktop action primitives (normalized 0..1000 coordinates).
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum Action {
    Click {
        x: f64,
        y: f64,
        #[serde(default = "default_left_button")]
        button: String,
        #[serde(default = "default_one_click")]
        clicks: u32,
    },
    Move {
        x: f64,
        y: f64,
        #[serde(default)]
        relative: bool,
    },
    Drag {
        from_x: f64,
        from_y: f64,
        to_x: f64,
        to_y: f64,
    },
    Scroll {
        x: f64,
        y: f64,
        delta_x: i32,
        delta_y: i32,
    },
    TypeText {
        text: String,
        #[serde(default)]
        submit: bool,
    },
    PressKey {
        keys: Vec<String>,
        #[serde(default)]
        hold_ms: Option<u64>,
    },
    Wait {
        ms: u64,
        #[serde(default)]
        reason: String,
    },
    RequestZoom {
        x: f64,
        y: f64,
        w: f64,
        h: f64,
    },
    AskUser {
        question: String,
        #[serde(default)]
        options: Vec<String>,
    },
    Finish {
        status: String,
        summary: String,
        #[serde(default)]
        display_mode: Option<String>,
        #[serde(default)]
        font_color: Option<String>,
        #[serde(default)]
        keep_content: bool,
    },
    ConsultPlanner {
        question: String,
    },
}

impl Action {
    pub fn short_label(&self) -> String {
        match self {
            Action::Click {
                x,
                y,
                button,
                clicks,
            } => format!("click({button}x{clicks} @ {:.0},{:.0})", x, y),
            Action::Move { x, y, relative } => {
                if *relative {
                    format!("move(rel {:.0},{:.0})", x, y)
                } else {
                    format!("move({:.0},{:.0})", x, y)
                }
            }
            Action::Drag {
                from_x,
                from_y,
                to_x,
                to_y,
            } => format!("drag({:.0},{:.0}->{:.0},{:.0})", from_x, from_y, to_x, to_y),
            Action::Scroll { delta_y, .. } => format!("scroll(dy={delta_y})"),
            Action::TypeText { text, submit } => {
                let preview: String = text.chars().take(16).collect();
                format!("type(\"{preview}\"{})", if *submit { "+Enter" } else { "" })
            }
            Action::PressKey { keys, hold_ms } => match hold_ms {
                Some(ms) if *ms > 50 => format!("key({} {}ms)", keys.join("+"), ms),
                _ => format!("key({})", keys.join("+")),
            },
            Action::Wait { ms, .. } => format!("wait({ms}ms)"),
            Action::RequestZoom { x, y, w, h } => {
                format!("zoom({:.0},{:.0} {:.0}x{:.0})", x, y, w, h)
            }
            Action::AskUser { .. } => "ask_user".to_string(),
            Action::Finish { status, .. } => format!("finish({status})"),
            Action::ConsultPlanner { question } => {
                let preview: String = question.chars().take(16).collect();
                format!("consult_planner(\"{preview}\")")
            }
        }
    }
}

fn default_left_button() -> String {
    "left".to_string()
}

fn default_one_click() -> u32 {
    1
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TokenUsage {
    pub input_tokens: u64,
    pub output_tokens: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ToolReceipt {
    pub ok: bool,
    pub code: String,
    pub detail: String,
    pub latency_ms: u64,
    pub screen_changed: bool,
}

/// Protocol-agnostic structured tool call proposal emitted once per response.
#[derive(Debug, Clone)]
pub struct ProposedToolCall {
    pub call_id: String,
    pub action: Action,
    pub reason: String,
}

/// Immutable turn identity bound when a model turn is initiated so late events
/// from superseded turns can never adopt a newer Revision (P0-01 fence).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct TurnContext {
    pub revision: u64,
    pub turn_id: u64,
}

/// Protocol-agnostic events emitted upward from any `ModelSession` adapter (Qwen-Omni / MiniCPM-o / HTTP VLM).
#[derive(Debug, Clone)]
pub enum SessionEvent {
    Subtitle(String),
    ToolCallsBatch {
        calls: Vec<ProposedToolCall>,
        model_note: String,
        /// `None` if server response could not be bound to a locally issued turn (P0-04).
        turn: Option<TurnContext>,
        /// Usage atomically attached to this `response.done` (P1-05).
        usage: Option<TokenUsage>,
    },
    MalformedAction {
        call_id: String,
        name: String,
        error: String,
        /// Sibling `call_id`s from the same server response that must still receive
        /// cancellation outputs so function-call history never leaks unanswered IDs.
        sibling_call_ids: Vec<String>,
        turn: Option<TurnContext>,
        usage: Option<TokenUsage>,
    },
    TurnFinished {
        summary: String,
        turn: Option<TurnContext>,
        usage: Option<TokenUsage>,
    },
    /// Real server-side progress for an in-flight turn (e.g. MiniCPM `response.unit.started`),
    /// allowing Runner to transition from first-event timeout to absolute turn hard deadline.
    TurnProgress {
        turn: Option<TurnContext>,
    },
    Usage(TokenUsage),
    ContentFiltered {
        detail: String,
    },
    Reconnecting {
        attempt: u32,
    },
    /// Non-fatal protocol/server error: log, backoff/retry or pause for user, never silently kill task.
    RecoverableError(String),
    /// Transport closed (unexpected disconnect) -> trigger automatic reconnect.
    StreamClosed(String),
    Error(String),
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ConnectionTestResult {
    pub ok: bool,
    pub latency_ms: u64,
    pub models_count: usize,
    pub models: Vec<String>,
    pub message: String,
}

/// Provider-agnostic connectivity check & model list fetcher via OpenAI-compatible `GET /models`.
pub async fn test_provider_connection(provider: &ProviderProfile) -> ConnectionTestResult {
    let base = provider.api_base.trim().trim_end_matches('/');
    if base.is_empty() {
        return ConnectionTestResult {
            ok: false,
            latency_ms: 0,
            models_count: 0,
            models: Vec::new(),
            message: "请先填写 OpenAI 兼容接口地址 (Base URL)".to_string(),
        };
    }

    if provider.id != "ollama" && provider.api_key.trim().is_empty() {
        return ConnectionTestResult {
            ok: false,
            latency_ms: 0,
            models_count: 0,
            models: Vec::new(),
            message: format!("请先填写 {} 的 API Key", provider.name),
        };
    }

    let url = format!("{base}/models");
    let client = match reqwest::Client::builder()
        .timeout(Duration::from_secs(10))
        .build()
    {
        Ok(c) => c,
        Err(e) => {
            return ConnectionTestResult {
                ok: false,
                latency_ms: 0,
                models_count: 0,
                models: Vec::new(),
                message: format!("初始化 HTTP 客户端失败: {e}"),
            };
        }
    };

    let started = Instant::now();
    let mut req = client.get(&url);
    if !provider.api_key.trim().is_empty() {
        req = req.bearer_auth(provider.api_key.trim());
    }

    let resp = match req.send().await {
        Ok(r) => r,
        Err(e) => {
            return ConnectionTestResult {
                ok: false,
                latency_ms: started.elapsed().as_millis() as u64,
                models_count: 0,
                models: Vec::new(),
                message: format!("连接失败: {e}"),
            };
        }
    };

    let latency_ms = started.elapsed().as_millis() as u64;
    let status = resp.status();
    let body = resp.text().await.unwrap_or_default();

    if !status.is_success() {
        let preview: String = body.chars().take(180).collect();
        return ConnectionTestResult {
            ok: false,
            latency_ms,
            models_count: 0,
            models: Vec::new(),
            message: format!("接口返回 HTTP {} ({}ms): {}", status.as_u16(), latency_ms, preview),
        };
    }

    let mut models: Vec<String> = Vec::new();
    if let Ok(json) = serde_json::from_str::<serde_json::Value>(&body) {
        if let Some(arr) = json.get("data").and_then(|d| d.as_array()) {
            for item in arr {
                if let Some(id) = item.get("id").and_then(|v| v.as_str()) {
                    models.push(id.to_string());
                }
            }
        }
    }
    models.sort();
    models.dedup();

    ConnectionTestResult {
        ok: true,
        latency_ms,
        models_count: models.len(),
        models,
        message: format!("连接成功 ({}ms)", latency_ms),
    }
}
