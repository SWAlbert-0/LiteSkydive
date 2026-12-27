use serde::{Deserialize, Serialize};
use std::fs;
use std::path::PathBuf;

fn default_execution_engine() -> String {
    "realtime_stream".to_string()
}

fn default_bailian_id() -> String {
    "bailian".to_string()
}

fn default_capture_monitor() -> String {
    "primary".to_string()
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ProviderProfile {
    pub id: String,
    pub name: String,
    pub api_base: String,
    #[serde(default)]
    pub ws_host: String,
    #[serde(default)]
    pub api_key: String,
    #[serde(default)]
    pub workspace_id: String,
    #[serde(default)]
    pub cached_models: Vec<String>,
}

#[derive(Debug, Clone)]
pub struct ResolvedEndpoint {
    pub provider_id: String,
    pub api_base: String,
    pub ws_host: String,
    pub api_key: String,
    pub model: String,
}

impl ResolvedEndpoint {
    pub fn is_local(&self) -> bool {
        let lower = self.api_base.to_lowercase();
        self.provider_id == "ollama"
            || lower.contains("localhost")
            || lower.contains("127.0.0.1")
    }

    pub fn has_credentials(&self) -> bool {
        !self.api_key.trim().is_empty() || self.is_local()
    }

    pub fn realtime_ws_url(&self) -> String {
        let host = self.ws_host.trim();
        let model = self.model.trim();
        if self.provider_id == "openai" || host == "api.openai.com" {
            format!("wss://api.openai.com/v1/realtime?model={model}")
        } else {
            format!("wss://{host}/api-ws/v1/realtime?model={model}")
        }
    }
}

pub fn default_providers() -> Vec<ProviderProfile> {
    vec![
        ProviderProfile {
            id: "bailian".to_string(),
            name: "阿里云百炼 (DashScope)".to_string(),
            api_base: "https://dashscope.aliyuncs.com/compatible-mode/v1".to_string(),
            ws_host: "dashscope.aliyuncs.com".to_string(),
            api_key: String::new(),
            workspace_id: String::new(),
            cached_models: Vec::new(),
        },
        ProviderProfile {
            id: "volcengine".to_string(),
            name: "火山引擎方舟 (豆包 / UI-TARS)".to_string(),
            api_base: "https://ark.cn-beijing.volces.com/api/v3".to_string(),
            ws_host: String::new(),
            api_key: String::new(),
            workspace_id: String::new(),
            cached_models: Vec::new(),
        },
        ProviderProfile {
            id: "zhipu".to_string(),
            name: "智谱清言 (BigModel / GLM)".to_string(),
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
            name: "月之暗面 (Kimi / Moonshot)".to_string(),
            api_base: "https://api.moonshot.cn/v1".to_string(),
            ws_host: String::new(),
            api_key: String::new(),
            workspace_id: String::new(),
            cached_models: Vec::new(),
        },
        ProviderProfile {
            id: "minimax".to_string(),
            name: "MiniMax (稀宇科技)".to_string(),
            api_base: "https://api.minimaxi.com/v1".to_string(),
            ws_host: String::new(),
            api_key: String::new(),
            workspace_id: String::new(),
            cached_models: Vec::new(),
        },
        ProviderProfile {
            id: "openai".to_string(),
            name: "OpenAI / 兼容中转 (OpenRouter)".to_string(),
            api_base: "https://api.openai.com/v1".to_string(),
            ws_host: "api.openai.com".to_string(),
            api_key: String::new(),
            workspace_id: String::new(),
            cached_models: Vec::new(),
        },
        ProviderProfile {
            id: "ollama".to_string(),
            name: "本地模型 (Ollama / vLLM / LM Studio)".to_string(),
            api_base: "http://127.0.0.1:11434/v1".to_string(),
            ws_host: String::new(),
            api_key: String::new(),
            workspace_id: String::new(),
            cached_models: Vec::new(),
        },
    ]
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AppConfig {
    // 1. Model & Multi-Provider API
    pub provider: String,
    pub workspace_id: String,
    pub api_host: String,
    pub openai_compatible_base: String,
    pub api_key: String,
    #[serde(default = "default_providers")]
    pub providers: Vec<ProviderProfile>,
    #[serde(default = "default_execution_engine")]
    pub execution_engine: String, // "realtime_stream" | "http_vlm"
    #[serde(default = "default_bailian_id")]
    pub realtime_provider: String,
    pub realtime_model: String,
    pub realtime_voice: String,
    #[serde(default = "default_bailian_id")]
    pub fast_eye_provider: String,
    pub fast_eye_model: String,
    #[serde(default = "default_bailian_id")]
    pub deep_planner_provider: String,
    pub deep_planner_model: String,
    pub speed_tier: String, // "eco" | "balanced" | "fastest"

    // 2. Capture & Cost
    pub idle_fps: f32,
    pub active_fps: f32,
    pub capture_max_width: u32,
    pub exclude_overlay_from_capture: bool,
    #[serde(default = "default_capture_monitor")]
    pub capture_monitor: String, // "primary" | "active_window" | "monitor:<index>"

    // 3. Voice & Shortcuts
    pub wake_shortcut: String,
    pub double_esc_emergency_stop: bool,
    pub physical_mouse_override: bool,
    pub vad_mode: String, // "semantic_vad" | "server_vad"

    // 4. Overlay Visuals
    pub cursor_color: String,
    pub show_edge_glow: bool,
    pub show_subtitles: bool,
    pub overlay_opacity: f32,

    // 5. Safety & Privacy
    pub confirm_send_message: bool,
    pub confirm_delete_file: bool,
    pub confirm_payment: bool,
    pub confirm_terminal_cmd: bool,
    pub privacy_blacklist: Vec<String>,
}

impl Default for AppConfig {
    fn default() -> Self {
        Self {
            provider: "bailian".to_string(),
            workspace_id: String::new(),
            api_host: "dashscope.aliyuncs.com".to_string(),
            openai_compatible_base: "https://dashscope.aliyuncs.com/compatible-mode/v1"
                .to_string(),
            api_key: String::new(),
            providers: default_providers(),
            execution_engine: default_execution_engine(),
            realtime_provider: "bailian".to_string(),
            realtime_model: "qwen3.8-omni-flash-realtime".to_string(),
            realtime_voice: "Tina".to_string(),
            fast_eye_provider: "bailian".to_string(),
            fast_eye_model: "qwen3.8-27b".to_string(),
            deep_planner_provider: "bailian".to_string(),
            deep_planner_model: "qwen4-max".to_string(),
            speed_tier: "balanced".to_string(),

            idle_fps: 1.0,
            active_fps: 5.0,
            capture_max_width: 1280,
            exclude_overlay_from_capture: true,
            capture_monitor: default_capture_monitor(),

            wake_shortcut: "Alt+Space".to_string(),
            double_esc_emergency_stop: true,
            physical_mouse_override: false,
            vad_mode: "semantic_vad".to_string(),

            cursor_color: "#2563eb".to_string(),
            show_edge_glow: true,
            show_subtitles: true,
            overlay_opacity: 0.92,

            confirm_send_message: true,
            confirm_delete_file: true,
            confirm_payment: true,
            confirm_terminal_cmd: true,
            privacy_blacklist: vec![
                "1Password".to_string(),
                "KeePass".to_string(),
                "Bitwarden".to_string(),
                "网银".to_string(),
            ],
        }
    }
}

impl AppConfig {
    /// Ensures all built-in providers exist and keeps legacy top-level Bailian fields in sync.
    pub fn normalize(&mut self) {
        let defaults = default_providers();
        for def in defaults {
            if !self.providers.iter().any(|p| p.id == def.id) {
                self.providers.push(def);
            }
        }
        // Migrate legacy top-level Bailian credentials into providers["bailian"] if needed
        if let Some(b) = self.providers.iter_mut().find(|p| p.id == "bailian") {
            if b.api_key.trim().is_empty() && !self.api_key.trim().is_empty() {
                b.api_key = self.api_key.clone();
            }
            if !self.openai_compatible_base.trim().is_empty() && b.api_base.trim().is_empty() {
                b.api_base = self.openai_compatible_base.clone();
            }
            if !self.api_host.trim().is_empty() && b.ws_host.trim().is_empty() {
                b.ws_host = self.api_host.clone();
            }
            if !self.workspace_id.trim().is_empty() && b.workspace_id.trim().is_empty() {
                b.workspace_id = self.workspace_id.clone();
            }
            // Mirror Bailian back to legacy fields so older call sites remain 100% consistent
            self.api_key = b.api_key.clone();
            self.openai_compatible_base = b.api_base.clone();
            self.api_host = b.ws_host.clone();
            self.workspace_id = b.workspace_id.clone();
        }
        if self.realtime_provider.trim().is_empty() {
            self.realtime_provider = "bailian".to_string();
        }
        if self.fast_eye_provider.trim().is_empty() {
            self.fast_eye_provider = "bailian".to_string();
        }
        if self.deep_planner_provider.trim().is_empty() {
            self.deep_planner_provider = "bailian".to_string();
        }
    }

    pub fn get_provider(&self, id: &str) -> Option<&ProviderProfile> {
        self.providers.iter().find(|p| p.id == id)
    }

    /// Resolves `(provider_id, api_base, ws_host, api_key, model)` for any of the 3 agent roles:
    /// `"realtime"` | `"fast_eye"` | `"deep_planner"`.
    pub fn resolve_role(&self, role: &str) -> ResolvedEndpoint {
        let (pid, model) = match role {
            "realtime" => (&self.realtime_provider, &self.realtime_model),
            "deep_planner" => (&self.deep_planner_provider, &self.deep_planner_model),
            _ => (&self.fast_eye_provider, &self.fast_eye_model),
        };
        if let Some(p) = self.get_provider(pid) {
            ResolvedEndpoint {
                provider_id: p.id.clone(),
                api_base: p.api_base.trim().trim_end_matches('/').to_string(),
                ws_host: p.ws_host.trim().to_string(),
                api_key: p.api_key.trim().to_string(),
                model: model.trim().to_string(),
            }
        } else {
            ResolvedEndpoint {
                provider_id: self.provider.clone(),
                api_base: self.openai_compatible_base.trim().trim_end_matches('/').to_string(),
                ws_host: self.api_host.trim().to_string(),
                api_key: self.api_key.trim().to_string(),
                model: model.trim().to_string(),
            }
        }
    }
}

pub fn config_path() -> PathBuf {
    #[cfg(feature = "desktop-bench")]
    if let Some(root) = crate::desktop_bench::directory() {
        return root.join("config.json");
    }
    user_config_path()
}

fn user_config_path() -> PathBuf {
    let base = std::env::var("APPDATA")
        .map(PathBuf::from)
        .unwrap_or_else(|_| PathBuf::from("."));
    base.join("LiteSkydive").join("config.json")
}

/// One-time migration from legacy `%APPDATA%\SwiftDive` or `%APPDATA%\LocalSkydive` to `%APPDATA%\LiteSkydive`.
#[cfg(not(feature = "desktop-bench"))]
fn migrate_legacy_data_dir_if_needed() {
    let base = std::env::var("APPDATA")
        .map(PathBuf::from)
        .unwrap_or_else(|_| PathBuf::from("."));
    let new_dir = base.join("LiteSkydive");
    if new_dir.join("config.json").exists() {
        return;
    }
    let Some(legacy_dir) = ["SwiftDive", "LocalSkydive"]
        .into_iter()
        .map(|name| base.join(name))
        .find(|dir| dir.exists())
    else {
        return;
    };
    if fs::create_dir_all(&new_dir).is_ok() {
        for fname in ["config.json", "playbooks.json", "usage_stats.json"] {
            let src = legacy_dir.join(fname);
            let dst = new_dir.join(fname);
            if src.exists() && !dst.exists() {
                let _ = fs::copy(&src, &dst);
            }
        }
    }
}

pub fn load_config() -> AppConfig {
    #[cfg(not(feature = "desktop-bench"))]
    migrate_legacy_data_dir_if_needed();
    let path = user_config_path();
    let mut cfg = if let Ok(raw) = fs::read_to_string(&path) {
        let clean = raw.trim_start_matches('\u{feff}');
        serde_json::from_str::<AppConfig>(clean).unwrap_or_default()
    } else {
        AppConfig::default()
    };
    cfg.normalize();
    #[cfg(feature = "desktop-bench")]
    {
        cfg.double_esc_emergency_stop = true;
        cfg.physical_mouse_override = true;
        cfg.capture_monitor = "primary".into();
    }
    cfg
}

pub fn save_config_to_disk(cfg: &AppConfig) -> Result<(), String> {
    #[cfg(feature = "desktop-bench")]
    if crate::desktop_bench::directory().is_some() {
        return Err("评测进程不保存模型设置".into());
    }
    let mut normalized = cfg.clone();
    normalized.normalize();
    let path = config_path();
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).map_err(|e| format!("创建配置目录失败: {e}"))?;
    }
    let data =
        serde_json::to_string_pretty(&normalized).map_err(|e| format!("序列化配置失败: {e}"))?;
    fs::write(&path, data).map_err(|e| format!("写入配置文件失败: {e}"))?;
    Ok(())
}

pub fn parse_bailian_csv(csv_path: &str, current: &AppConfig) -> Result<AppConfig, String> {
    let content =
        fs::read_to_string(csv_path).map_err(|e| format!("读取 CSV 文件失败 ({csv_path}): {e}"))?;
    let content = content.trim_start_matches('\u{feff}');
    let mut next = current.clone();
    next.normalize();
    let mut key = String::new();
    let mut host = String::new();
    let mut base = String::new();
    let mut ws_id = String::new();
    for line in content.lines() {
        if let Some((k, v)) = line.split_once(',') {
            match k.trim() {
                "apiKey" => key = v.trim().to_string(),
                "apiHost" => host = v.trim().to_string(),
                "openAiCompatible" => base = v.trim().to_string(),
                "workspaceId" => ws_id = v.trim().to_string(),
                _ => {}
            }
        }
    }
    if key.is_empty() {
        return Err("CSV 中未找到 apiKey 字段".to_string());
    }
    if let Some(b) = next.providers.iter_mut().find(|p| p.id == "bailian") {
        b.api_key = key;
        if !host.is_empty() {
            b.ws_host = host;
        }
        if !base.is_empty() {
            b.api_base = base;
        }
        if !ws_id.is_empty() {
            b.workspace_id = ws_id;
        }
    }
    next.normalize();
    Ok(next)
}
