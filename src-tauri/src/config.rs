use serde::{Deserialize, Serialize};
use std::fs;
use std::path::PathBuf;

use crate::platform::dpapi;
use crate::storage;

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ProviderProfile {
    pub id: String,
    pub name: String,
    pub api_base: String,
    pub ws_host: String,
    pub api_key: String,
    #[serde(default)]
    pub workspace_id: String,
    #[serde(default)]
    pub cached_models: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AppConfig {
    pub providers: Vec<ProviderProfile>,

    // Role bindings (no duplicated legacy top-level key/host fields)
    pub controller_provider: String,
    pub controller_model: String,
    pub planner_enabled: bool,
    pub planner_provider: String,
    pub planner_model: String,
    pub auto_learning: bool,

    // Capture & performance
    pub capture_monitor: String,
    pub capture_max_width: u32,
    pub idle_fps: f32,
    pub active_fps: f32,
    pub exclude_overlay_from_capture: bool,

    // Shortcuts & takeover
    pub wake_shortcut: String,
    pub double_esc_emergency_stop: bool,
    pub physical_mouse_override: bool,
    pub takeover_idle_ms: u64,

    // Overlay appearance
    pub cursor_color: String,
    pub show_edge_glow: bool,
    pub show_subtitles: bool,
    /// `"below_pill"` (default: sleek step capsule directly below the floating pill) or
    /// `"screen_bottom"` (classic pill caption at the bottom of the screen).
    #[serde(default = "default_subtitle_position")]
    pub subtitle_position: String,
    pub overlay_opacity: f32,
    /// `"sync_parallel"` (Plan 1: zero-latency single-clock dual-drive) or
    /// `"visual_lead"` (Plan 2: visual trajectory lead-in before physical click).
    #[serde(default = "default_cursor_preview_mode")]
    pub cursor_preview_mode: String,

    // Floating input pill adaptive expansion (with strict upper/lower bounds)
    #[serde(default = "default_pill_max_width")]
    pub pill_max_width: u32,
    #[serde(default = "default_pill_max_lines")]
    pub pill_max_lines: u32,

    // On-screen inquiry answer card appearance
    #[serde(default = "default_answer_font_color")]
    pub answer_font_color: String,
    /// `"glass"` (frosted glass synced with light/dark theme) or `"transparent"` (minimal floating text).
    #[serde(default = "default_answer_bg_mode")]
    pub answer_bg_mode: String,

    // Safety, privacy & budget guardrails
    pub confirm_send_message: bool,
    pub confirm_delete_file: bool,
    pub confirm_payment: bool,
    pub confirm_terminal_cmd: bool,
    pub privacy_blacklist: Vec<String>,
    pub max_steps_per_task: u32,
    pub max_task_cost_cny: f64,
    pub max_daily_cost_cny: f64,

    // Trace export governance
    pub trace_recording_enabled: bool,
    pub max_stored_traces: u32,
}

fn default_cursor_preview_mode() -> String {
    "visual_lead".to_string()
}

fn default_subtitle_position() -> String {
    "below_pill".to_string()
}

pub const PILL_MIN_WIDTH: u32 = 460;
pub const PILL_DEFAULT_MAX_WIDTH: u32 = 680;
pub const PILL_HARD_MAX_WIDTH: u32 = 840;
pub const PILL_MIN_LINES: u32 = 1;
pub const PILL_DEFAULT_MAX_LINES: u32 = 2;
pub const PILL_HARD_MAX_LINES: u32 = 4;
pub const DEFAULT_ANSWER_FONT_COLOR: &str = "#0f172a";

fn default_pill_max_width() -> u32 {
    PILL_DEFAULT_MAX_WIDTH
}

fn default_pill_max_lines() -> u32 {
    PILL_DEFAULT_MAX_LINES
}

fn default_answer_font_color() -> String {
    DEFAULT_ANSWER_FONT_COLOR.to_string()
}

fn default_answer_bg_mode() -> String {
    "glass".to_string()
}

/// Validates and normalizes a CSS hex color (`#rgb` / `#rrggbb`) or common color name
/// (Chinese/English) into a safe lowercase `#rrggbb` string. Rejects arbitrary CSS injection.
pub fn sanitize_answer_color(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.len() > 32 {
        return None;
    }
    if let Some(hex) = trimmed.strip_prefix('#') {
        if hex.len() == 6 && hex.bytes().all(|b| b.is_ascii_hexdigit()) {
            return Some(format!("#{}", hex.to_ascii_lowercase()));
        }
        if hex.len() == 3 && hex.bytes().all(|b| b.is_ascii_hexdigit()) {
            let mut out = String::with_capacity(7);
            out.push('#');
            for ch in hex.chars() {
                let lc = ch.to_ascii_lowercase();
                out.push(lc);
                out.push(lc);
            }
            return Some(out);
        }
        return None;
    }

    let lower = trimmed.to_ascii_lowercase();
    let mapped = match lower.as_str() {
        "black" | "ink" | "default" | "墨黑" | "黑色" | "黑" | "默认" | "默认色" => "#0f172a",
        "white" | "白色" | "白" | "纯白" => "#ffffff",
        "blue" | "蓝色" | "蓝" | "深蓝" | "天蓝" | "科技蓝" => "#2563eb",
        "red" | "红色" | "红" | "深红" | "珊瑚红" => "#dc2626",
        "green" | "绿色" | "绿" | "翠绿" | "翡翠绿" => "#16a34a",
        "yellow" | "amber" | "gold" | "黄色" | "黄" | "琥珀" | "琥珀黄" | "金色" => "#d97706",
        "orange" | "橙色" | "橙" | "橘色" => "#ea580c",
        "purple" | "violet" | "紫色" | "紫" | "紫罗兰" => "#7c3aed",
        "pink" | "rose" | "粉色" | "粉" | "玫瑰红" => "#db2777",
        "cyan" | "teal" | "青色" | "青" | "蓝绿" => "#0891b2",
        "gray" | "grey" | "slate" | "灰色" | "灰" => "#475569",
        _ => return None,
    };
    Some(mapped.to_string())
}

pub fn normalize_answer_bg_mode(raw: &str) -> String {
    if raw.trim().eq_ignore_ascii_case("transparent") {
        "transparent".to_string()
    } else {
        "glass".to_string()
    }
}

/// Clamps configurable UI limits and normalizes appearance enums so malformed config
/// values can never break native window geometry or inject unsafe CSS.
pub fn normalize_ui_fields(cfg: &mut AppConfig) {
    cfg.pill_max_width = cfg
        .pill_max_width
        .clamp(PILL_MIN_WIDTH, PILL_HARD_MAX_WIDTH);
    cfg.pill_max_lines = cfg
        .pill_max_lines
        .clamp(PILL_MIN_LINES, PILL_HARD_MAX_LINES);
    cfg.answer_font_color = sanitize_answer_color(&cfg.answer_font_color)
        .unwrap_or_else(|| DEFAULT_ANSWER_FONT_COLOR.to_string());
    cfg.answer_bg_mode = normalize_answer_bg_mode(&cfg.answer_bg_mode);
}

impl Default for AppConfig {
    fn default() -> Self {
        Self {
            providers: default_providers(),
            controller_provider: "bailian".to_string(),
            controller_model: "qwen3.8-omni-flash-realtime".to_string(),
            planner_enabled: true,
            planner_provider: "minimax".to_string(),
            planner_model: "MiniMax-M4".to_string(),
            auto_learning: true,

            capture_monitor: "primary".to_string(),
            capture_max_width: 1280,
            idle_fps: 1.0,
            active_fps: 4.0,
            exclude_overlay_from_capture: true,

            wake_shortcut: "Alt+Space".to_string(),
            double_esc_emergency_stop: true,
            physical_mouse_override: true,
            takeover_idle_ms: 1000,

            cursor_color: "#2563eb".to_string(),
            show_edge_glow: true,
            show_subtitles: true,
            subtitle_position: default_subtitle_position(),
            overlay_opacity: 0.92,
            cursor_preview_mode: default_cursor_preview_mode(),
            pill_max_width: default_pill_max_width(),
            pill_max_lines: default_pill_max_lines(),
            answer_font_color: default_answer_font_color(),
            answer_bg_mode: default_answer_bg_mode(),

            confirm_send_message: true,
            confirm_delete_file: true,
            confirm_payment: true,
            confirm_terminal_cmd: true,
            privacy_blacklist: vec![
                "1Password".to_string(),
                "Bitwarden".to_string(),
                "KeePass".to_string(),
                "密码".to_string(),
                "微信支付".to_string(),
                "支付宝".to_string(),
                "网上银行".to_string(),
            ],
            max_steps_per_task: 35,
            max_task_cost_cny: 2.0,
            max_daily_cost_cny: 20.0,

            trace_recording_enabled: true,
            max_stored_traces: 50,
        }
    }
}

pub fn default_providers() -> Vec<ProviderProfile> {
    vec![
        ProviderProfile {
            id: "bailian".to_string(),
            name: "阿里云百炼 (DashScope)".to_string(),
            api_base: "https://dashscope.aliyuncs.com/compatible-mode/v1".to_string(),
            ws_host: "wss://dashscope.aliyuncs.com/api-ws/v1/realtime".to_string(),
            api_key: String::new(),
            workspace_id: String::new(),
            cached_models: Vec::new(),
        },
        ProviderProfile {
            id: "modelbest".to_string(),
            name: "面壁智能 (ModelBest)".to_string(),
            api_base: "https://api.modelbest.cn/v1".to_string(),
            ws_host: "wss://api.modelbest.cn/v1/realtime".to_string(),
            api_key: String::new(),
            workspace_id: String::new(),
            cached_models: Vec::new(),
        },
        ProviderProfile {
            id: "minimax".to_string(),
            name: "MiniMax 开放平台".to_string(),
            api_base: "https://api.minimax.chat/v1".to_string(),
            ws_host: String::new(),
            api_key: String::new(),
            workspace_id: String::new(),
            cached_models: Vec::new(),
        },
        ProviderProfile {
            id: "volcengine".to_string(),
            name: "火山方舟 (Volcengine)".to_string(),
            api_base: "https://ark.cn-beijing.volces.com/api/v3".to_string(),
            ws_host: String::new(),
            api_key: String::new(),
            workspace_id: String::new(),
            cached_models: Vec::new(),
        },
        ProviderProfile {
            id: "zhipu".to_string(),
            name: "智谱开放平台 (GLM)".to_string(),
            api_base: "https://open.bigmodel.cn/api/paas/v4".to_string(),
            ws_host: String::new(),
            api_key: String::new(),
            workspace_id: String::new(),
            cached_models: Vec::new(),
        },
        ProviderProfile {
            id: "deepseek".to_string(),
            name: "DeepSeek".to_string(),
            api_base: "https://api.deepseek.com/v1".to_string(),
            ws_host: String::new(),
            api_key: String::new(),
            workspace_id: String::new(),
            cached_models: Vec::new(),
        },
        ProviderProfile {
            id: "moonshot".to_string(),
            name: "月之暗面 (Moonshot)".to_string(),
            api_base: "https://api.moonshot.cn/v1".to_string(),
            ws_host: String::new(),
            api_key: String::new(),
            workspace_id: String::new(),
            cached_models: Vec::new(),
        },
        ProviderProfile {
            id: "openai".to_string(),
            name: "OpenAI".to_string(),
            api_base: "https://api.openai.com/v1".to_string(),
            ws_host: "wss://api.openai.com/v1/realtime".to_string(),
            api_key: String::new(),
            workspace_id: String::new(),
            cached_models: Vec::new(),
        },
        ProviderProfile {
            id: "ollama".to_string(),
            name: "Ollama 本地服务".to_string(),
            api_base: "http://127.0.0.1:11434/v1".to_string(),
            ws_host: String::new(),
            api_key: String::new(),
            workspace_id: String::new(),
            cached_models: Vec::new(),
        },
    ]
}

fn config_path() -> Result<PathBuf, String> {
    Ok(storage::data_dir()?.join("config.json"))
}

/// Ensures any newly introduced default providers are present without overwriting existing entries.
fn merge_default_providers(cfg: &mut AppConfig) {
    let defaults = default_providers();
    for def in defaults {
        if !cfg.providers.iter().any(|p| p.id == def.id) {
            cfg.providers.push(def);
        }
    }
}

pub fn load_config() -> AppConfig {
    let Ok(path) = config_path() else {
        return AppConfig::default();
    };
    if !path.exists() {
        let cfg = AppConfig::default();
        let _ = save_config(&cfg);
        return cfg;
    }
    let Ok(raw) = fs::read_to_string(&path) else {
        return AppConfig::default();
    };
    let mut cfg: AppConfig = serde_json::from_str(&raw).unwrap_or_default();
    merge_default_providers(&mut cfg);
    normalize_ui_fields(&mut cfg);
    for p in &mut cfg.providers {
        if !p.api_key.is_empty() {
            match dpapi::decrypt_secret(&p.api_key) {
                Ok(plain) => p.api_key = plain,
                Err(e) => {
                    tracing::warn!("解密服务商 {} 密钥失败: {}", p.id, e);
                    p.api_key.clear();
                }
            }
        }
    }
    cfg
}

pub fn save_config(cfg: &AppConfig) -> Result<(), String> {
    let mut to_store = cfg.clone();
    merge_default_providers(&mut to_store);
    normalize_ui_fields(&mut to_store);

    for p in &mut to_store.providers {
        if !p.api_key.is_empty() {
            p.api_key = dpapi::encrypt_secret(&p.api_key)?;
        }
    }

    let bytes = serde_json::to_vec_pretty(&to_store)
        .map_err(|e| format!("序列化配置失败: {e}"))?;
    let path = config_path()?;
    storage::write_atomic(&path, &bytes)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ui_config_normalization_clamps_bounds_and_rejects_bad_colors() {
        let mut cfg = AppConfig::default();
        assert_eq!(cfg.pill_max_width, 680);
        assert_eq!(cfg.pill_max_lines, 2);
        assert_eq!(cfg.answer_font_color, "#0f172a");
        assert_eq!(cfg.answer_bg_mode, "glass");

        cfg.pill_max_width = 9999;
        cfg.pill_max_lines = 99;
        cfg.answer_font_color = "red; position:fixed".to_string();
        cfg.answer_bg_mode = "weird".to_string();
        normalize_ui_fields(&mut cfg);
        assert_eq!(cfg.pill_max_width, PILL_HARD_MAX_WIDTH);
        assert_eq!(cfg.pill_max_lines, PILL_HARD_MAX_LINES);
        assert_eq!(cfg.answer_font_color, DEFAULT_ANSWER_FONT_COLOR);
        assert_eq!(cfg.answer_bg_mode, "glass");

        cfg.pill_max_width = 100;
        cfg.pill_max_lines = 0;
        cfg.answer_font_color = "#ABC".to_string();
        cfg.answer_bg_mode = "TRANSPARENT".to_string();
        normalize_ui_fields(&mut cfg);
        assert_eq!(cfg.pill_max_width, PILL_MIN_WIDTH);
        assert_eq!(cfg.pill_max_lines, PILL_MIN_LINES);
        assert_eq!(cfg.answer_font_color, "#aabbcc");
        assert_eq!(cfg.answer_bg_mode, "transparent");
    }
}
