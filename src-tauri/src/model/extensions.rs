//! V2 Extension Interface Reservations (DESIGN.md §1 / §7.1 M5).
//!
//! Defines zero-overhead Rust trait and type boundaries for two planned V2 capabilities
//! without coupling unfinished UI or runtime dependencies into V1:
//! 1. **Guide Mode** (`ExecutionMode::Guide` + `GuidePresenter`): highlights targets on the
//!    transparent Overlay and coaches the user step-by-step without calling `SendInput`.
//! 2. **Full-Duplex Voice** (`VoiceChannelConfig` + `VoiceInputStream` / `AudioOutputSink`):
//!    plugs microphone PCM16 capture (VAD) and optional TTS audio playback directly into
//!    `ModelSession` (`QwenRealtimeSession::set_transcription_enabled` & `MiniCpmDuplexSession`).

use async_trait::async_trait;
use serde::{Deserialize, Serialize};

/// Top-level execution mode for a task session.
/// V1 always uses `ExecutionMode::Agent`; V2 can switch to `Guide` without changing `ModelSession`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ExecutionMode {
    /// Autonomous execution via Windows `SendInput` (V1 default).
    #[default]
    Agent,
    /// Visual-only coaching: highlights controls and prompts the user without physical input injection.
    Guide,
}

/// Visual hint emitted by `GuidePresenter` when running in `ExecutionMode::Guide`.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct GuideHint {
    pub step: u32,
    pub instruction: String,
    /// Optional normalized (0..1000) point or bounding box `[x, y, w, h]` to highlight on Overlay.
    pub highlight_box: Option<[f64; 4]>,
    pub target_point: Option<[f64; 2]>,
    pub suggested_keys: Vec<String>,
}

/// V2 boundary for Guide Mode presenters (e.g., Overlay spotlight + click-detection auto-advance).
#[async_trait]
pub trait GuidePresenter: Send + Sync {
    async fn show_hint(&self, hint: GuideHint) -> Result<(), String>;
    async fn clear_hint(&self) -> Result<(), String>;
}

/// V2 voice channel configuration reserved for future microphone + TTS duplex interaction.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct VoiceChannelConfig {
    pub enabled: bool,
    pub sample_rate_hz: u32,
    pub channels: u16,
    /// When true, speaking interrupts ongoing TTS output and pauses active desktop actions.
    pub barge_in_enabled: bool,
    pub tts_enabled: bool,
}

impl Default for VoiceChannelConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            sample_rate_hz: 16_000,
            channels: 1,
            barge_in_enabled: true,
            tts_enabled: false,
        }
    }
}

/// Raw PCM16 audio chunk exchanged between local audio devices and realtime `ModelSession`s.
#[derive(Debug, Clone)]
pub struct AudioChunk {
    pub pcm16_le: Vec<u8>,
    pub sample_rate_hz: u32,
    pub speech_detected: bool,
}

/// V2 boundary for local microphone capture + Voice Activity Detection (VAD).
#[async_trait]
pub trait VoiceInputStream: Send + Sync {
    async fn start(&self) -> Result<(), String>;
    async fn next_chunk(&self) -> Option<AudioChunk>;
    async fn stop(&self) -> Result<(), String>;
}

/// V2 boundary for low-latency TTS audio playback with immediate barge-in cancellation.
#[async_trait]
pub trait AudioOutputSink: Send + Sync {
    async fn enqueue_pcm16(&self, chunk: AudioChunk) -> Result<(), String>;
    async fn flush_and_stop(&self) -> Result<(), String>;
}
