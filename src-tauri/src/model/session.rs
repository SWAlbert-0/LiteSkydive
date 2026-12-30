use async_trait::async_trait;
use std::sync::atomic::AtomicBool;
use std::sync::Arc;
use tokio::sync::mpsc;

use crate::config::{AppConfig, ProviderProfile};
use crate::model::http_vlm::HttpVlmSession;
use crate::model::minicpm_duplex::MiniCpmDuplexSession;
use crate::model::qwen_realtime::QwenRealtimeSession;
use crate::model::{SessionEvent, TurnContext};

/// Protocol-agnostic session interface shared by Qwen-Omni Realtime (M2),
/// MiniCPM-o `fc_duplex` (M5), and future HTTP VLM adapters.
#[async_trait]
pub trait ModelSession: Send + Sync {
    fn protocol_id(&self) -> &'static str;

    /// Feeds a live JPEG video frame into the session.
    /// - For full-duplex adapters (e.g. MiniCPM-o), streams directly over the wire.
    /// - For Manual-mode commit adapters (Qwen-Omni), updates the local hot-frame slot
    ///   so turn boundaries always commit the freshest frame without stale frame pileup.
    async fn push_frame(&self, frame_jpeg_b64: String, is_keyframe: bool) -> Result<(), String>;

    /// Clears any locally cached video frame (invoked immediately on privacy shield/blacklist hits).
    async fn clear_cached_frame(&self) {}

    /// Binds a live atomic privacy-shield flag so the transport writer aborts queued image uploads
    /// immediately if privacy shield flips on mid-flight (P0-03).
    fn bind_privacy_shield_flag(&self, _flag: Arc<AtomicBool>) {}

    /// Sends a user instruction or mid-task steering message bound to an immutable `turn` context.
    /// When `trigger_response` is true, commits the latest hot frame and starts model generation.
    async fn send_user_text(
        &self,
        text: String,
        trigger_response: bool,
        turn: TurnContext,
    ) -> Result<(), String>;

    /// Sends objective execution receipts for one or more tool calls from a finished response,
    /// attaches the exact fresh post-action frame (`visual_frame_b64`) and triggers the next model turn
    /// bound to an immutable `turn` context.
    async fn send_tool_results(
        &self,
        results: Vec<ToolResultPayload>,
        visual_frame_b64: String,
        roi_image_b64: Option<String>,
        next_turn_note: String,
        turn: TurnContext,
    ) -> Result<(), String>;

    /// Delivers leftover tool outputs whose turns were superseded by user pause/steering, without starting a turn.
    async fn deliver_tool_outputs_only(&self, _results: Vec<ToolResultPayload>) -> Result<(), String> {
        Ok(())
    }

    /// Cancels any in-flight model generation immediately (Revision fencing / emergency stop).
    async fn interrupt(&self) -> Result<(), String>;

    /// Dynamically toggles server-side audio transcription (ASR) without reconnecting.
    /// - Text-only mode (default): `false` (avoid wasting server ASR turns on silent audio anchors).
    /// - Future microphone voice mode: dynamically enable when live transcript UI captions are needed.
    async fn set_transcription_enabled(&self, _enabled: bool) -> Result<(), String> {
        Ok(())
    }

    /// Cleanly shuts down the underlying transport.
    async fn close(&self) -> Result<(), String>;
}

#[derive(Debug, Clone)]
pub struct ToolResultPayload {
    pub call_id: String,
    pub receipt_json: String,
}

pub struct ConnectedSession {
    pub session: Arc<dyn ModelSession>,
    pub events: mpsc::UnboundedReceiver<SessionEvent>,
}

/// Automatically selects and connects the right `ModelSession` adapter based on `(provider, model)`.
pub fn resolve_protocol_kind(provider_id: &str, model: &str) -> &'static str {
    let model_lower = model.trim().to_ascii_lowercase();
    if provider_id == "modelbest" && model_lower.contains("minicpm-o") {
        return "minicpm-o-fc-duplex";
    }
    if (provider_id == "bailian" || provider_id == "openai")
        && (model_lower.contains("realtime") || model_lower.contains("omni"))
    {
        return "qwen-omni-realtime-ws";
    }
    "openai-http-vlm"
}

pub async fn open_controller_session(
    cfg: &AppConfig,
    system_prompt: String,
    privacy_flag: Option<Arc<AtomicBool>>,
) -> Result<ConnectedSession, String> {
    let provider: &ProviderProfile = cfg
        .providers
        .iter()
        .find(|p| p.id == cfg.controller_provider)
        .ok_or_else(|| format!("未找到主控服务商配置: {}", cfg.controller_provider))?;

    let model = cfg.controller_model.trim();
    if model.is_empty() {
        return Err("请先在「模型与接口」中配置视觉主控模型 ID".to_string());
    }

    match resolve_protocol_kind(&provider.id, model) {
        "minicpm-o-fc-duplex" => {
            let (session, events) = MiniCpmDuplexSession::connect_with_privacy(
                provider,
                model,
                system_prompt,
                privacy_flag,
            )
            .await?;
            Ok(ConnectedSession {
                session: Arc::new(session),
                events,
            })
        }
        "qwen-omni-realtime-ws" => {
            if privacy_flag
                .as_ref()
                .map(|f| f.load(std::sync::atomic::Ordering::Acquire))
                .unwrap_or(false)
            {
                return Err("隐私遮蔽已开启，中止 Qwen-Omni 建连".to_string());
            }
            let (session, events) =
                QwenRealtimeSession::connect(provider, model, system_prompt).await?;
            if let Some(flag) = privacy_flag {
                session.bind_privacy_shield_flag(flag);
            }
            Ok(ConnectedSession {
                session: Arc::new(session),
                events,
            })
        }
        _ => {
            let (session, events) = HttpVlmSession::connect_with_privacy(
                provider,
                model,
                system_prompt,
                privacy_flag,
            )
            .await?;
            Ok(ConnectedSession {
                session: Arc::new(session),
                events,
            })
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resolves_three_supported_protocols_accurately() {
        assert_eq!(
            resolve_protocol_kind("modelbest", "MiniCPM-o-5.5"),
            "minicpm-o-fc-duplex"
        );
        assert_eq!(
            resolve_protocol_kind("modelbest", "MiniCPM-V-4.7-35B-A3B"),
            "openai-http-vlm"
        );
        assert_eq!(
            resolve_protocol_kind("bailian", "qwen3.8-omni-flash-realtime"),
            "qwen-omni-realtime-ws"
        );
        assert_eq!(
            resolve_protocol_kind("openai", "gpt-realtime"),
            "qwen-omni-realtime-ws"
        );
        assert_eq!(
            resolve_protocol_kind("volcengine", "doubao-1-5-ui-tars-250428"),
            "openai-http-vlm"
        );
        assert_eq!(
            resolve_protocol_kind("ollama", "qwen2.5vl:7b"),
            "openai-http-vlm"
        );
    }
}
