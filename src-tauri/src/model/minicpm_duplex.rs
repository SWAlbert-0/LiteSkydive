use async_trait::async_trait;
use base64::engine::general_purpose::STANDARD as BASE64;
use base64::Engine;
use futures_util::{SinkExt, StreamExt};
use serde_json::{json, Value};
use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::sync::{mpsc, Notify};
use tokio::task::JoinHandle;
use tokio_tungstenite::tungstenite::client::IntoClientRequest;
use tokio_tungstenite::tungstenite::http::HeaderValue;
use tokio_tungstenite::tungstenite::Message;

use crate::config::ProviderProfile;
use crate::model::qwen_realtime::qwen_tool_definitions;
use crate::model::session::{ModelSession, ToolResultPayload};
use crate::model::tools::parse_action_from_tool_call;
use crate::model::{ProposedToolCall, SessionEvent, TokenUsage, TurnContext};

/// Cap raw JPEG bytes so `input.append` (which also carries 1s silent PCM16 base64 ~43KB)
/// stays comfortably below typical 256KB WebSocket text frame limits.
const MAX_MINICPM_JPEG_BYTES: usize = 145_000;
const MAX_WS_TEXT_FRAME_BYTES: usize = 255_000;
/// Maximum automatic follow-up units when MiniCPM-o returns `budget_reached` or keeps
/// streaming an open `tool_call.begin` across multiple 1s duplex units (~150-250ms each).
const MAX_CONTINUATION_UNITS: u8 = 12;

enum OutboundCmd {
    StartTurn {
        tool_outputs: Vec<ToolResultPayload>,
        visual_b64: String,
        user_text: String,
        turn: TurnContext,
    },
    ContinueUnit {
        turn: TurnContext,
    },
    DeliverOutputsOnly(Vec<ToolResultPayload>),
    Cancel,
    Close,
}

#[derive(Debug, Clone)]
struct ActiveDuplexTurn {
    turn: TurnContext,
    continuation_count: u8,
    cancelled: bool,
    fallback_visual_b64: String,
}

#[derive(Debug, PartialEq, Eq)]
enum WsSendError {
    PrivacyBlocked,
    FrameTooLarge(String),
    Transport(String),
}

/// Unified WS frame sender used by BOTH `session.init` (P2-03) and the Writer task (P0-03).
/// Enforces live privacy check, frame size cap, and 5s write timeout right before transmission.
async fn send_ws_frame<S, F>(
    sink: &mut S,
    text: String,
    is_privacy_shielded: &F,
) -> Result<(), WsSendError>
where
    S: futures_util::Sink<Message> + Unpin,
    S::Error: std::fmt::Display,
    F: Fn() -> bool,
{
    if is_privacy_shielded() {
        return Err(WsSendError::PrivacyBlocked);
    }
    if text.len() > MAX_WS_TEXT_FRAME_BYTES {
        return Err(WsSendError::FrameTooLarge(format!(
            "MiniCPM-o 消息长度 {} 超过帧上限 {}",
            text.len(),
            MAX_WS_TEXT_FRAME_BYTES
        )));
    }
    tokio::time::timeout(Duration::from_secs(5), sink.send(Message::Text(text.into())))
        .await
        .map_err(|_| WsSendError::Transport("MiniCPM-o WebSocket 底层发送超时 (5s)".to_string()))?
        .map_err(|e| WsSendError::Transport(format!("{e}")))
}

/// 1.0s of 16kHz mono PCM16 silence (16000 samples * 2 = 32000 bytes), matching
/// MiniCPM-o `unit_policy.unit_sec = 1.0` in `mode=omni`.
fn silence_pcm16_1s_b64() -> &'static str {
    static ONCE: std::sync::OnceLock<String> = std::sync::OnceLock::new();
    ONCE.get_or_init(|| BASE64.encode(vec![0u8; 32_000])).as_str()
}

fn ensure_minicpm_jpeg_within_limit(jpeg_bytes: &[u8]) -> Result<Vec<u8>, String> {
    if jpeg_bytes.len() <= MAX_MINICPM_JPEG_BYTES {
        return Ok(jpeg_bytes.to_vec());
    }
    let img = image::load_from_memory_with_format(jpeg_bytes, image::ImageFormat::Jpeg)
        .map_err(|e| format!("无法解码超限 JPEG 进行二次压缩: {e}"))?;
    let mut max_dim = 960u32;
    let mut quality = 66u8;
    for _ in 0..16 {
        let rgb = img
            .resize(max_dim, max_dim, image::imageops::FilterType::Triangle)
            .into_rgb8();
        let mut buf = std::io::Cursor::new(Vec::new());
        let mut enc = image::codecs::jpeg::JpegEncoder::new_with_quality(&mut buf, quality);
        if enc
            .encode(
                rgb.as_raw(),
                rgb.width(),
                rgb.height(),
                image::ExtendedColorType::Rgb8,
            )
            .is_ok()
        {
            let out = buf.into_inner();
            if out.len() <= MAX_MINICPM_JPEG_BYTES {
                return Ok(out);
            }
        }
        if quality > 24 {
            quality = quality.saturating_sub(12).max(20);
        } else if max_dim > 256 {
            max_dim = ((max_dim * 3) / 4).max(256);
            quality = 54;
        } else {
            break;
        }
    }
    Err(format!(
        "图片压缩后仍超过 MiniCPM-o {} 字节单帧上限",
        MAX_MINICPM_JPEG_BYTES
    ))
}

fn decode_and_cap_b64(b64: &str) -> Result<String, String> {
    let bytes = BASE64
        .decode(b64)
        .map_err(|e| format!("图片 Base64 非法: {e}"))?;
    let capped = ensure_minicpm_jpeg_within_limit(&bytes)?;
    Ok(BASE64.encode(capped))
}

fn append_dedup_outputs(target: &mut Vec<ToolResultPayload>, incoming: Vec<ToolResultPayload>) {
    for item in incoming {
        if !target.iter().any(|existing| existing.call_id == item.call_id) {
            target.push(item);
        }
    }
}

fn preserve_turn_outputs(
    superseded: Option<OutboundCmd>,
    pre_outputs: &mut Vec<ToolResultPayload>,
) {
    if let Some(OutboundCmd::StartTurn { tool_outputs, .. }) = superseded {
        append_dedup_outputs(pre_outputs, tool_outputs);
    }
}

/// Builds the MiniCPM-o `session.init` payload for `fc_duplex` text+vision mode.
pub fn build_session_init_payload(system_prompt: &str) -> Value {
    json!({
        "type": "session.init",
        "payload": {
            "fc_duplex": true,
            "generate_audio": false,
            "system": {
                "segments": [
                    { "kind": "text", "text": system_prompt }
                ],
                "tools": qwen_tool_definitions()
            }
        }
    })
}

/// Builds an `input.append` unit payload carrying 1s silent PCM16 audio + 1 capped JPEG frame.
pub fn build_input_append_payload(input_id: &str, image_b64: &str) -> Result<String, String> {
    let capped_b64 = decode_and_cap_b64(image_b64)?;
    let msg = json!({
        "type": "input.append",
        "input": {
            "input_id": input_id,
            "audio_base64": silence_pcm16_1s_b64(),
            "video_frames": [capped_b64]
        }
    })
    .to_string();
    if msg.len() > MAX_WS_TEXT_FRAME_BYTES {
        return Err(format!(
            "MiniCPM-o input.append 帧长度 {} 超过上限 {}",
            msg.len(),
            MAX_WS_TEXT_FRAME_BYTES
        ));
    }
    Ok(msg)
}

/// Fallback XML parser in case `response.tool_call.done` ever omits `call` object
/// and only provides `full_text` like `<function name="click"><param name="x">500</param></function>`.
fn parse_xml_tool_call_fallback(full_text: &str) -> Option<(String, String)> {
    let fn_start = full_text.find("<function")?;
    let rest = &full_text[fn_start..];
    let name_marker = "name=\"";
    let name_pos = rest.find(name_marker)? + name_marker.len();
    let name_end = rest[name_pos..].find('"')? + name_pos;
    let name = rest[name_pos..name_end].trim().to_string();
    if name.is_empty() {
        return None;
    }

    let mut args = serde_json::Map::new();
    let mut cursor = &rest[name_end..];
    while let Some(p_idx) = cursor.find("<param") {
        let after_p = &cursor[p_idx..];
        let Some(pn_start) = after_p.find(name_marker) else {
            break;
        };
        let pn_val_start = pn_start + name_marker.len();
        let Some(pn_end_rel) = after_p[pn_val_start..].find('"') else {
            break;
        };
        let param_name = after_p[pn_val_start..pn_val_start + pn_end_rel].trim();
        let Some(gt_rel) = after_p[pn_val_start + pn_end_rel..].find('>') else {
            break;
        };
        let val_start = pn_val_start + pn_end_rel + gt_rel + 1;
        let Some(close_rel) = after_p[val_start..].find("</param>") else {
            break;
        };
        let raw_val = after_p[val_start..val_start + close_rel].trim();
        let json_val = serde_json::from_str::<Value>(raw_val)
            .unwrap_or_else(|_| Value::String(raw_val.to_string()));
        args.insert(param_name.to_string(), json_val);
        cursor = &after_p[val_start + close_rel + "</param>".len()..];
    }

    let args_json = serde_json::to_string(&Value::Object(args)).ok()?;
    Some((name, args_json))
}

fn extract_call_id(val: &Value) -> Option<String> {
    val.get("tool_call_id")
        .or_else(|| val.get("call_id"))
        .or_else(|| val.get("id"))
        .and_then(|x| x.as_str())
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
}

/// Extracts `(call_id, name, args_json)` from a `response.tool_call.done` event.
pub fn extract_tool_call_done(val: &Value) -> Option<(String, String, String)> {
    let call_id = extract_call_id(val)?;

    if let Some(call_obj) = val.get("call").and_then(|c| c.as_object()) {
        let name = call_obj
            .get("name")
            .and_then(|n| n.as_str())
            .unwrap_or("")
            .trim()
            .to_string();
        if !name.is_empty() {
            let args_json = match call_obj.get("arguments") {
                Some(Value::String(s)) => s.clone(),
                Some(other) => other.to_string(),
                None => "{}".to_string(),
            };
            return Some((call_id, name, args_json));
        }
    }

    let full_text = val.get("full_text").and_then(|s| s.as_str()).unwrap_or("");
    let (name, args_json) = parse_xml_tool_call_fallback(full_text)?;
    Some((call_id, name, args_json))
}

#[derive(Debug, Clone)]
struct CompletedRawCall {
    call_id: String,
    name: String,
    args_json: String,
    /// Originating `TurnContext` recorded at `response.tool_call.begin` (P0-02).
    origin_turn: Option<TurnContext>,
}

/// Pure stateful parser for a MiniCPM-o `fc_duplex` event stream.
#[derive(Default)]
pub struct MiniCpmUnitParser {
    current_turn: Option<TurnContext>,
    accum_turn_id: Option<u64>,
    accum_input_tokens: u64,
    accum_output_tokens: u64,
    spoken_buf: String,
    unit_tool_chars: usize,
    /// P0-02: maps `call_id -> originating TurnContext` captured on first `response.tool_call.begin`
    /// so a tool call started in an old Revision can NEVER adopt a newer Turn's Revision.
    call_origins: HashMap<String, Option<TurnContext>>,
    completed_calls: Vec<CompletedRawCall>,
    non_spoken_end_reason: Option<String>,
    last_kv_cache_len: u64,
    last_vision_tokens: u64,
}

#[derive(Debug, Clone)]
pub enum UnitCompletionAction {
    EmitEvents(Vec<SessionEvent>),
    NeedContinuation { turn: TurnContext },
    IgnoreCancelled,
}

impl MiniCpmUnitParser {
    pub fn with_initial_kv(initial_kv: u64) -> Self {
        Self {
            last_kv_cache_len: initial_kv,
            ..Default::default()
        }
    }

    pub fn current_turn(&self) -> Option<TurnContext> {
        self.current_turn
    }

    pub fn bind_unit_turn(&mut self, turn: Option<TurnContext>) {
        let next_tid = turn.map(|t| t.turn_id);
        if next_tid != self.accum_turn_id {
            self.accum_turn_id = next_tid;
            self.accum_input_tokens = 0;
            self.accum_output_tokens = 0;
        }
        self.current_turn = turn;
        self.spoken_buf.clear();
        self.unit_tool_chars = 0;
        self.completed_calls.clear();
        self.non_spoken_end_reason = None;
        self.last_vision_tokens = 0;
    }

    /// Handles a non-terminal event inside a unit; may emit immediate subtitle deltas or errors.
    pub fn handle_mid_unit_event(
        &mut self,
        val: &Value,
        turn_cancelled: bool,
        completed_call_ids: &Arc<Mutex<HashSet<String>>>,
    ) -> Vec<SessionEvent> {
        let mut out = Vec::new();
        let t = val.get("type").and_then(|x| x.as_str()).unwrap_or("");
        match t {
            "response.spoken.delta" => {
                let mut delta = String::new();
                if let Some(steps) = val.get("steps").and_then(|s| s.as_array()) {
                    for st in steps {
                        if let Some(txt) = st.get("text").and_then(|x| x.as_str()) {
                            delta.push_str(txt);
                        }
                    }
                } else if let Some(txt) = val
                    .get("delta")
                    .or_else(|| val.get("text"))
                    .and_then(|x| x.as_str())
                {
                    delta.push_str(txt);
                }
                if !delta.is_empty() {
                    self.spoken_buf.push_str(&delta);
                    if !turn_cancelled {
                        out.push(SessionEvent::Subtitle(delta));
                    }
                }
            }
            "response.tool_call.begin" => {
                // P0-02: lock originating TurnContext on the very first begin for this call_id
                if let Some(cid) = extract_call_id(val) {
                    self.call_origins.entry(cid).or_insert(self.current_turn);
                }
            }
            "response.tool_call.delta" => {
                if let Some(cid) = extract_call_id(val) {
                    self.call_origins.entry(cid).or_insert(self.current_turn);
                }
                if let Some(steps) = val.get("steps").and_then(|s| s.as_array()) {
                    for st in steps {
                        if let Some(txt) = st.get("text").and_then(|x| x.as_str()) {
                            self.unit_tool_chars = self.unit_tool_chars.saturating_add(txt.len());
                        }
                    }
                }
            }
            "response.tool_call.done" => {
                if let Some((cid, name, args_json)) = extract_tool_call_done(val) {
                    if let Ok(mut set) = completed_call_ids.lock() {
                        set.insert(cid.clone());
                    }
                    // P0-02: prefer originating turn captured at tool_call.begin.
                    // If begin was never seen for this call_id, check if any older unresolved origin
                    // exists -> fail closed with None; otherwise bind to current_turn.
                    let origin_turn = match self.call_origins.remove(&cid) {
                        Some(orig) => orig,
                        None => {
                            if !self.call_origins.is_empty() {
                                None
                            } else {
                                self.current_turn
                            }
                        }
                    };
                    self.completed_calls.push(CompletedRawCall {
                        call_id: cid,
                        name,
                        args_json,
                        origin_turn,
                    });
                }
            }
            "response.non_spoken.end" => {
                if let Some(reason) = val.get("reason").and_then(|r| r.as_str()) {
                    self.non_spoken_end_reason = Some(reason.to_string());
                }
            }
            "error" => {
                let msg = val
                    .get("message")
                    .or_else(|| val.get("error").and_then(|e| e.get("message")))
                    .and_then(|x| x.as_str())
                    .unwrap_or("MiniCPM-o 服务端返回错误");
                out.push(SessionEvent::RecoverableError(msg.to_string()));
            }
            _ => {}
        }
        out
    }

    /// Finalizes a unit when `response.unit.metrics` arrives and returns the next step.
    pub fn finish_unit(
        &mut self,
        metrics_val: &Value,
        turn_cancelled: bool,
        continuation_count: u8,
    ) -> UnitCompletionAction {
        let kv_now_opt = metrics_val
            .get("kv_cache_length")
            .and_then(|x| x.as_u64());
        let vision_tokens = metrics_val
            .get("vision_tokens")
            .and_then(|x| x.as_u64())
            .unwrap_or(0);
        self.last_vision_tokens = vision_tokens;

        let est_out_chars = (self.spoken_buf.chars().count() + self.unit_tool_chars / 2) as u64;
        if let Some(kv_now) = kv_now_opt {
            if kv_now >= self.last_kv_cache_len {
                let kv_delta = kv_now - self.last_kv_cache_len;
                self.last_kv_cache_len = kv_now;
                if kv_delta > 0 {
                    let est_out = est_out_chars.clamp(1, kv_delta);
                    let est_in = kv_delta.saturating_sub(est_out).max(vision_tokens);
                    self.accum_input_tokens = self.accum_input_tokens.saturating_add(est_in);
                    self.accum_output_tokens = self.accum_output_tokens.saturating_add(est_out);
                }
            } else {
                // P2-01: KV cache compacted/shrunk on server -> reset baseline and record conservative floor.
                self.last_kv_cache_len = kv_now;
                if vision_tokens > 0 || est_out_chars > 0 {
                    self.accum_input_tokens =
                        self.accum_input_tokens.saturating_add(vision_tokens);
                    self.accum_output_tokens =
                        self.accum_output_tokens.saturating_add(est_out_chars);
                }
            }
        }

        let take_usage = |in_tok: &mut u64, out_tok: &mut u64| -> Option<TokenUsage> {
            let i = std::mem::take(in_tok);
            let o = std::mem::take(out_tok);
            if i > 0 || o > 0 {
                Some(TokenUsage {
                    input_tokens: i,
                    output_tokens: o,
                })
            } else {
                None
            }
        };

        let unit_turn = self.current_turn.take();
        let spoken_note = self.spoken_buf.trim().to_string();
        let end_reason = self.non_spoken_end_reason.take().unwrap_or_default();
        let raw_calls = std::mem::take(&mut self.completed_calls);

        // Case 1: One or more completed tool calls arrived in this unit.
        // Emit even when cancelled so runner.rs fences by TurnContext and sends cancellation tool_results!
        if !raw_calls.is_empty() {
            let usage = take_usage(&mut self.accum_input_tokens, &mut self.accum_output_tokens);

            // P0-02: Determine effective TurnContext from originating call_origins.
            // If ANY call originated from a different turn than `unit_turn` (or None),
            // NEVER attach `unit_turn` — attach the stale origin (or None if mixed) and trigger
            // a clean session resync so the new turn cannot execute a superseded action!
            let first_origin = raw_calls[0].origin_turn;
            let all_same_origin = raw_calls.iter().all(|c| c.origin_turn == first_origin);
            let cross_turn_contamination =
                !all_same_origin || first_origin.is_none() || first_origin != unit_turn;
            let effective_turn = if all_same_origin { first_origin } else { None };

            let all_ids: Vec<String> = raw_calls.iter().map(|c| c.call_id.clone()).collect();
            let mut parsed: Vec<ProposedToolCall> = Vec::new();
            let mut malformed: Option<(String, String, String)> = None;
            for c in raw_calls {
                match parse_action_from_tool_call(&c.name, &c.args_json) {
                    Ok((action, reason)) => {
                        parsed.push(ProposedToolCall {
                            call_id: c.call_id,
                            action,
                            reason,
                        });
                    }
                    Err(err) => {
                        if malformed.is_none() {
                            malformed = Some((c.call_id, c.name, err));
                        }
                    }
                }
            }

            let mut events = Vec::new();
            if let Some((bad_cid, bad_name, bad_err)) = malformed {
                let sibling_call_ids: Vec<String> = all_ids
                    .into_iter()
                    .filter(|id| id != &bad_cid)
                    .collect();
                events.push(SessionEvent::MalformedAction {
                    call_id: bad_cid,
                    name: bad_name,
                    error: bad_err,
                    sibling_call_ids,
                    turn: effective_turn,
                    usage,
                });
            } else {
                events.push(SessionEvent::ToolCallsBatch {
                    calls: parsed,
                    model_note: spoken_note,
                    turn: effective_turn,
                    usage,
                });
            }

            if cross_turn_contamination && !turn_cancelled {
                events.push(SessionEvent::RecoverableError(
                    "MiniCPM-o 检测到跨回合遗留工具调用，触发会话同步重建 (status=incomplete)"
                        .to_string(),
                ));
            }
            return UnitCompletionAction::EmitEvents(events);
        }

        if turn_cancelled {
            // P2-01: still report already-incurred multi-unit token usage on cancel
            if let Some(u) = take_usage(&mut self.accum_input_tokens, &mut self.accum_output_tokens)
            {
                return UnitCompletionAction::EmitEvents(vec![SessionEvent::Usage(u)]);
            }
            return UnitCompletionAction::IgnoreCancelled;
        }

        let has_open_tool_call = !self.call_origins.is_empty();

        // Case 2: An open `tool_call.begin` is still mid-stream, OR server hit per-unit token
        // budget (`budget_reached`) -> MUST keep continuing in the SAME TurnContext; NEVER emit
        // premature `TurnFinished` while a tool call is half-open on the server!
        if has_open_tool_call || end_reason == "budget_reached" {
            if let Some(turn) = unit_turn {
                if continuation_count < MAX_CONTINUATION_UNITS {
                    return UnitCompletionAction::NeedContinuation { turn };
                }
                if has_open_tool_call {
                    let _ = take_usage(&mut self.accum_input_tokens, &mut self.accum_output_tokens);
                    return UnitCompletionAction::EmitEvents(vec![SessionEvent::RecoverableError(
                        "MiniCPM-o 工具调用跨单元续跑超限，触发会话同步重建 (status=incomplete)"
                            .to_string(),
                    )]);
                }
            }
        }

        // Case 3: In full-duplex mode, unit 0 often speaks a brief acknowledgement or listens
        // before starting `tool_call.begin` on the next unit (~150ms) -> allow up to 2 gentle
        // continuation units in the same TurnContext before declaring a text-only `TurnFinished`.
        if continuation_count < 2
            && (end_reason == "listen" || end_reason.is_empty() || !spoken_note.is_empty())
        {
            if let Some(turn) = unit_turn {
                return UnitCompletionAction::NeedContinuation { turn };
            }
        }

        // Case 4: Turn finished with spoken text only (or exhausted continuations) -> let runner prompt next step.
        let usage = take_usage(&mut self.accum_input_tokens, &mut self.accum_output_tokens);
        UnitCompletionAction::EmitEvents(vec![SessionEvent::TurnFinished {
            summary: spoken_note,
            turn: unit_turn,
            usage,
        }])
    }
}

/// Full-duplex `MiniCPM-o` (`fc_duplex`) realtime WebSocket session implementing `ModelSession`.
/// - Strictly binds every turn and `tool_call.begin` to an immutable `TurnContext` (P0-02).
/// - Handles multi-unit continuation across `budget_reached` transparently.
/// - Enforces live `privacy_shield` checks before EVERY transmitted WS frame including `session.init`
///   and individual `input.tool_result` frames (P0-03).
/// - Tracks server-completed `tool_call_id`s so `input.tool_result` is never sent for unknown/incomplete IDs.
pub struct MiniCpmDuplexSession {
    cmd_tx: mpsc::UnboundedSender<OutboundCmd>,
    latest_cached_frame: Arc<Mutex<Option<String>>>,
    privacy_shield_slot: Arc<Mutex<Option<Arc<AtomicBool>>>>,
    active_turn: Arc<Mutex<Option<ActiveDuplexTurn>>>,
    closed: Arc<AtomicBool>,
    close_notify: Arc<Notify>,
    writer_handle: Mutex<Option<JoinHandle<()>>>,
    reader_handle: Mutex<Option<JoinHandle<()>>>,
}

impl Drop for MiniCpmDuplexSession {
    fn drop(&mut self) {
        self.closed.store(true, Ordering::Release);
        let _ = self.cmd_tx.send(OutboundCmd::Close);
        self.close_notify.notify_waiters();
        if let Ok(mut h) = self.writer_handle.lock() {
            if let Some(handle) = h.take() {
                handle.abort();
            }
        }
        if let Ok(mut h) = self.reader_handle.lock() {
            if let Some(handle) = h.take() {
                handle.abort();
            }
        }
    }
}

impl MiniCpmDuplexSession {
    pub async fn connect(
        provider: &ProviderProfile,
        model: &str,
        system_prompt: String,
    ) -> Result<(Self, mpsc::UnboundedReceiver<SessionEvent>), String> {
        Self::connect_with_privacy(provider, model, system_prompt, None).await
    }

    pub async fn connect_with_privacy(
        provider: &ProviderProfile,
        model: &str,
        system_prompt: String,
        privacy_flag: Option<Arc<AtomicBool>>,
    ) -> Result<(Self, mpsc::UnboundedReceiver<SessionEvent>), String> {
        let is_init_shielded = || -> bool {
            privacy_flag
                .as_ref()
                .map(|f| f.load(Ordering::Acquire))
                .unwrap_or(false)
        };
        if is_init_shielded() {
            return Err("隐私遮蔽已开启，中止 MiniCPM-o 建连".to_string());
        }

        let ws_host = provider.ws_host.trim();
        if ws_host.is_empty() {
            return Err(format!("服务商 {} 缺少 Realtime WebSocket 地址", provider.name));
        }
        let api_key = provider.api_key.trim();
        if api_key.is_empty() {
            return Err(format!("请先填写 {} 的 API Key", provider.name));
        }

        let ws_url = if ws_host.contains('?') {
            format!("{ws_host}&model={model}&mode=omni")
        } else {
            format!("{ws_host}?model={model}&mode=omni")
        };

        let mut req = ws_url
            .as_str()
            .into_client_request()
            .map_err(|e| format!("构造 MiniCPM-o WebSocket 请求失败: {e}"))?;
        req.headers_mut().insert(
            "Authorization",
            HeaderValue::from_str(&format!("Bearer {api_key}"))
                .map_err(|e| format!("API Key Header 非法: {e}"))?,
        );

        let (ws_stream, _resp) = tokio::time::timeout(
            Duration::from_secs(10),
            tokio_tungstenite::connect_async(req),
        )
        .await
        .map_err(|_| "连接 MiniCPM-o Realtime 超时 (10s)".to_string())?
        .map_err(|e| format!("MiniCPM-o WebSocket 握手失败: {e}"))?;

        let (mut ws_sink, mut ws_source) = ws_stream.split();

        // 1. Send `session.init` through unified send_ws_frame (P0-03 privacy + P2-03 frame cap & 5s timeout)
        let init_payload = build_session_init_payload(&system_prompt);
        match send_ws_frame(&mut ws_sink, init_payload.to_string(), &is_init_shielded).await {
            Ok(()) => {}
            Err(WsSendError::PrivacyBlocked) => {
                let _ = tokio::time::timeout(Duration::from_millis(120), ws_sink.close()).await;
                return Err("隐私遮蔽已开启，中止 MiniCPM-o session.init 发送".to_string());
            }
            Err(WsSendError::FrameTooLarge(m)) => {
                let _ = tokio::time::timeout(Duration::from_millis(120), ws_sink.close()).await;
                return Err(format!("MiniCPM-o session.init 超出帧上限: {m}"));
            }
            Err(WsSendError::Transport(e)) => {
                return Err(format!("发送 MiniCPM-o session.init 失败: {e}"));
            }
        }

        let init_deadline = tokio::time::Instant::now() + Duration::from_secs(10);
        let mut created = false;
        while tokio::time::Instant::now() < init_deadline {
            if is_init_shielded() {
                let _ = tokio::time::timeout(Duration::from_millis(120), ws_sink.close()).await;
                return Err("隐私遮蔽已开启，终止 MiniCPM-o 握手".to_string());
            }
            let remain = init_deadline.saturating_duration_since(tokio::time::Instant::now());
            match tokio::time::timeout(remain, ws_source.next()).await {
                Ok(Some(Ok(Message::Text(txt)))) => {
                    if let Ok(v) = serde_json::from_str::<Value>(&txt) {
                        match v.get("type").and_then(|x| x.as_str()).unwrap_or("") {
                            "session.created" => {
                                created = true;
                                break;
                            }
                            "session.closed" => {
                                let reason = v
                                    .get("reason")
                                    .and_then(|r| r.as_str())
                                    .unwrap_or("unknown");
                                return Err(format!(
                                    "MiniCPM-o 会话初始化被服务端关闭: {reason}"
                                ));
                            }
                            "error" => {
                                let msg = v
                                    .get("message")
                                    .and_then(|m| m.as_str())
                                    .unwrap_or("session.init 失败");
                                return Err(format!("MiniCPM-o 建连报错: {msg}"));
                            }
                            _ => {}
                        }
                    }
                }
                Ok(Some(Ok(Message::Close(frame)))) => {
                    let detail = frame
                        .map(|f| format!("code={} reason={}", f.code, f.reason))
                        .unwrap_or_else(|| "服务端断开".to_string());
                    return Err(format!("MiniCPM-o 初始化阶段连接关闭: {detail}"));
                }
                Ok(Some(Ok(_))) => {}
                Ok(Some(Err(e))) => return Err(format!("MiniCPM-o 读取握手响应失败: {e}")),
                Ok(None) => return Err("MiniCPM-o 握手期间流意外结束".to_string()),
                Err(_) => break,
            }
        }
        if !created {
            return Err("等待 MiniCPM-o session.created 超时 (10s)".to_string());
        }

        let (event_tx, event_rx) = mpsc::unbounded_channel::<SessionEvent>();
        let (cmd_tx, mut cmd_rx) = mpsc::unbounded_channel::<OutboundCmd>();
        let latest_cached_frame: Arc<Mutex<Option<String>>> = Arc::new(Mutex::new(None));
        let privacy_shield_slot: Arc<Mutex<Option<Arc<AtomicBool>>>> =
            Arc::new(Mutex::new(privacy_flag));
        let active_turn: Arc<Mutex<Option<ActiveDuplexTurn>>> = Arc::new(Mutex::new(None));
        let completed_call_ids: Arc<Mutex<HashSet<String>>> = Arc::new(Mutex::new(HashSet::new()));
        let sent_unit_turns: Arc<Mutex<VecDeque<TurnContext>>> =
            Arc::new(Mutex::new(VecDeque::new()));
        let unit_in_flight = Arc::new(AtomicBool::new(false));
        let unit_done_notify = Arc::new(Notify::new());
        let closed = Arc::new(AtomicBool::new(false));
        let close_notify = Arc::new(Notify::new());
        let unit_seq = Arc::new(AtomicU64::new(1));

        // Writer task
        let w_closed = closed.clone();
        let w_err_tx = event_tx.clone();
        let w_priv_slot = privacy_shield_slot.clone();
        let w_latest_frame = latest_cached_frame.clone();
        let w_active_turn = active_turn.clone();
        let w_completed_ids = completed_call_ids.clone();
        let w_sent_turns = sent_unit_turns.clone();
        let w_unit_in_flight = unit_in_flight.clone();
        let w_unit_notify = unit_done_notify.clone();
        let w_unit_seq = unit_seq.clone();

        let writer_handle = tokio::spawn(async move {
            let mut pending_turn: Option<OutboundCmd> = None;
            let mut pending_pre_outputs: Vec<ToolResultPayload> = Vec::new();
            let mut pending_continuation: Option<TurnContext> = None;
            let mut replied_call_ids: HashSet<String> = HashSet::new();

            let is_privacy_shielded = || -> bool {
                w_priv_slot
                    .lock()
                    .ok()
                    .and_then(|g| g.as_ref().map(|f| f.load(Ordering::Acquire)))
                    .unwrap_or(false)
            };

            // Sends a batch of tool outputs checking privacy before EVERY individual frame
            // and marking `replied_call_ids` ONLY after `send_ws_frame` succeeds (P0-03).
            // Returns `Ok(remaining_unsent_due_to_privacy)` or `Err(transport_err)`.
            async fn transmit_tool_outputs<S, F>(
                sink: &mut S,
                outputs: Vec<ToolResultPayload>,
                completed: &Arc<Mutex<HashSet<String>>>,
                replied: &mut HashSet<String>,
                is_shielded: &F,
            ) -> Result<Vec<ToolResultPayload>, String>
            where
                S: futures_util::Sink<Message> + Unpin,
                S::Error: std::fmt::Display,
                F: Fn() -> bool,
            {
                let mut unsent = Vec::new();
                let mut blocked = false;
                for tr in outputs {
                    if replied.contains(&tr.call_id) {
                        continue;
                    }
                    let is_known = completed
                        .lock()
                        .ok()
                        .map(|set| set.contains(&tr.call_id))
                        .unwrap_or(false);
                    if !is_known {
                        tracing::debug!(
                            target: "minicpm_wire",
                            "跳过未在服务端完成(tool_call.done)的回执 call_id={}",
                            tr.call_id
                        );
                        continue;
                    }
                    if blocked || is_shielded() {
                        blocked = true;
                        unsent.push(tr);
                        continue;
                    }
                    let frame = json!({
                        "type": "input.tool_result",
                        "tool_call_id": tr.call_id,
                        "content": tr.receipt_json
                    })
                    .to_string();
                    match send_ws_frame(sink, frame, is_shielded).await {
                        Ok(()) => {
                            replied.insert(tr.call_id);
                        }
                        Err(WsSendError::PrivacyBlocked) => {
                            blocked = true;
                            unsent.push(tr);
                        }
                        Err(WsSendError::FrameTooLarge(m)) => {
                            tracing::warn!(target: "minicpm_wire", "跳过超限工具回执: {m}");
                        }
                        Err(WsSendError::Transport(e)) => {
                            return Err(e);
                        }
                    }
                }
                Ok(unsent)
            }

            loop {
                // 1. Flush queued StartTurn when no unit is currently in flight
                if pending_turn.is_some() && !w_unit_in_flight.load(Ordering::Acquire) {
                    if let Some(OutboundCmd::StartTurn {
                        tool_outputs,
                        visual_b64,
                        user_text,
                        turn,
                    }) = pending_turn.take()
                    {
                        pending_continuation = None;
                        if is_privacy_shielded() {
                            append_dedup_outputs(&mut pending_pre_outputs, tool_outputs);
                            tracing::info!(target: "minicpm_wire", "隐私遮蔽已开启，Writer 拦截并丢弃视觉回合");
                            continue;
                        }

                        let mut all_outputs = std::mem::take(&mut pending_pre_outputs);
                        append_dedup_outputs(&mut all_outputs, tool_outputs);

                        match transmit_tool_outputs(
                            &mut ws_sink,
                            all_outputs,
                            &w_completed_ids,
                            &mut replied_call_ids,
                            &is_privacy_shielded,
                        )
                        .await
                        {
                            Ok(unsent) if !unsent.is_empty() => {
                                // Privacy flipped on mid-batch -> retain unsent outputs and abort turn
                                append_dedup_outputs(&mut pending_pre_outputs, unsent);
                                tracing::info!(target: "minicpm_wire", "批量回执中途触发隐私遮蔽，暂存未发回执并终止本轮");
                                continue;
                            }
                            Ok(_) => {}
                            Err(e) => {
                                if !w_closed.load(Ordering::Acquire) {
                                    let _ = w_err_tx.send(SessionEvent::StreamClosed(format!(
                                        "MiniCPM-o 发送工具回执失败: {e}"
                                    )));
                                }
                                break;
                            }
                        }

                        if !user_text.trim().is_empty() {
                            let ev = json!({
                                "type": "input.standalone_event",
                                "content": user_text
                            });
                            match send_ws_frame(&mut ws_sink, ev.to_string(), &is_privacy_shielded)
                                .await
                            {
                                Ok(()) => {}
                                Err(WsSendError::PrivacyBlocked) => {
                                    tracing::info!(target: "minicpm_wire", "standalone_event 发送前检测到隐私遮蔽开启，终止本轮");
                                    continue;
                                }
                                Err(WsSendError::FrameTooLarge(m)) => {
                                    let _ = w_err_tx.send(SessionEvent::RecoverableError(m));
                                    continue;
                                }
                                Err(WsSendError::Transport(e)) => {
                                    if !w_closed.load(Ordering::Acquire) {
                                        let _ = w_err_tx.send(SessionEvent::StreamClosed(format!(
                                            "MiniCPM-o 发送文本指令失败: {e}"
                                        )));
                                    }
                                    break;
                                }
                            }
                        }

                        let uid = format!("u{}", w_unit_seq.fetch_add(1, Ordering::Relaxed));
                        match build_input_append_payload(&uid, &visual_b64) {
                            Ok(append_msg) => {
                                if is_privacy_shielded() {
                                    tracing::info!(target: "minicpm_wire", "编码完成后检测到隐私遮蔽开启，放弃推帧");
                                    continue;
                                }
                                if let Ok(mut at) = w_active_turn.lock() {
                                    *at = Some(ActiveDuplexTurn {
                                        turn,
                                        continuation_count: 0,
                                        cancelled: false,
                                        fallback_visual_b64: visual_b64,
                                    });
                                }
                                if let Ok(mut q) = w_sent_turns.lock() {
                                    q.push_back(turn);
                                }
                                w_unit_in_flight.store(true, Ordering::Release);
                                match send_ws_frame(&mut ws_sink, append_msg, &is_privacy_shielded)
                                    .await
                                {
                                    Ok(()) => {}
                                    Err(WsSendError::PrivacyBlocked) => {
                                        w_unit_in_flight.store(false, Ordering::Release);
                                        if let Ok(mut q) = w_sent_turns.lock() {
                                            let _ = q.pop_back();
                                        }
                                        if let Ok(mut at) = w_active_turn.lock() {
                                            *at = None;
                                        }
                                        tracing::info!(target: "minicpm_wire", "input.append 前检测到隐私遮蔽开启，终止推帧");
                                        continue;
                                    }
                                    Err(WsSendError::FrameTooLarge(m)) => {
                                        w_unit_in_flight.store(false, Ordering::Release);
                                        if let Ok(mut q) = w_sent_turns.lock() {
                                            let _ = q.pop_back();
                                        }
                                        if let Ok(mut at) = w_active_turn.lock() {
                                            *at = None;
                                        }
                                        let _ = w_err_tx.send(SessionEvent::RecoverableError(m));
                                        continue;
                                    }
                                    Err(WsSendError::Transport(e)) => {
                                        w_unit_in_flight.store(false, Ordering::Release);
                                        if let Ok(mut q) = w_sent_turns.lock() {
                                            let _ = q.pop_back();
                                        }
                                        if !w_closed.load(Ordering::Acquire) {
                                            let _ = w_err_tx.send(SessionEvent::StreamClosed(
                                                format!("MiniCPM-o 发送回合帧失败: {e}"),
                                            ));
                                        }
                                        break;
                                    }
                                }
                            }
                            Err(e) => {
                                tracing::warn!(target: "minicpm_wire", "跳过发送超限帧: {e}");
                                let _ = w_err_tx.send(SessionEvent::RecoverableError(e));
                                continue;
                            }
                        }
                        continue;
                    }
                }

                // 2. Flush automatic multi-unit continuation (`budget_reached`) when idle and not cancelled
                if pending_turn.is_none()
                    && pending_continuation.is_some()
                    && !w_unit_in_flight.load(Ordering::Acquire)
                {
                    let cont_turn = pending_continuation.take().unwrap();
                    if is_privacy_shielded() {
                        tracing::info!(target: "minicpm_wire", "隐私遮蔽已开启，中止多单元续跑");
                        if let Ok(mut at) = w_active_turn.lock() {
                            if at.as_ref().map(|a| a.turn) == Some(cont_turn) {
                                *at = None;
                            }
                        }
                        continue;
                    }
                    let cont_frame: Option<String> = {
                        let mut at_guard = w_active_turn.lock().ok();
                        match at_guard.as_mut().and_then(|g| g.as_mut()) {
                            Some(cur) if cur.turn == cont_turn && !cur.cancelled => {
                                cur.continuation_count = cur.continuation_count.saturating_add(1);
                                let fresh = w_latest_frame
                                    .lock()
                                    .ok()
                                    .and_then(|f| f.clone())
                                    .filter(|s| !s.is_empty());
                                Some(fresh.unwrap_or_else(|| cur.fallback_visual_b64.clone()))
                            }
                            _ => None,
                        }
                    };

                    if let Some(frame_b64) = cont_frame {
                        let uid = format!("u{}", w_unit_seq.fetch_add(1, Ordering::Relaxed));
                        match build_input_append_payload(&uid, &frame_b64) {
                            Ok(append_msg) => {
                                if is_privacy_shielded() {
                                    continue;
                                }
                                if let Ok(mut q) = w_sent_turns.lock() {
                                    q.push_back(cont_turn);
                                }
                                w_unit_in_flight.store(true, Ordering::Release);
                                match send_ws_frame(&mut ws_sink, append_msg, &is_privacy_shielded)
                                    .await
                                {
                                    Ok(()) => {}
                                    Err(WsSendError::PrivacyBlocked) => {
                                        w_unit_in_flight.store(false, Ordering::Release);
                                        if let Ok(mut q) = w_sent_turns.lock() {
                                            let _ = q.pop_back();
                                        }
                                        continue;
                                    }
                                    Err(WsSendError::FrameTooLarge(m)) => {
                                        w_unit_in_flight.store(false, Ordering::Release);
                                        if let Ok(mut q) = w_sent_turns.lock() {
                                            let _ = q.pop_back();
                                        }
                                        tracing::warn!(target: "minicpm_wire", "续跑单元超限: {m}");
                                        continue;
                                    }
                                    Err(WsSendError::Transport(e)) => {
                                        w_unit_in_flight.store(false, Ordering::Release);
                                        if let Ok(mut q) = w_sent_turns.lock() {
                                            let _ = q.pop_back();
                                        }
                                        if !w_closed.load(Ordering::Acquire) {
                                            let _ = w_err_tx.send(SessionEvent::StreamClosed(
                                                format!("MiniCPM-o 续跑单元发送失败: {e}"),
                                            ));
                                        }
                                        break;
                                    }
                                }
                            }
                            Err(e) => {
                                tracing::warn!(target: "minicpm_wire", "续跑单元编码失败: {e}");
                            }
                        }
                    }
                    continue;
                }

                // 3. Flush standalone pre-outputs when idle AND NOT privacy-shielded (P0-03 Path A)
                if pending_turn.is_none()
                    && pending_continuation.is_none()
                    && !pending_pre_outputs.is_empty()
                    && !w_unit_in_flight.load(Ordering::Acquire)
                    && !is_privacy_shielded()
                {
                    let to_send = std::mem::take(&mut pending_pre_outputs);
                    match transmit_tool_outputs(
                        &mut ws_sink,
                        to_send,
                        &w_completed_ids,
                        &mut replied_call_ids,
                        &is_privacy_shielded,
                    )
                    .await
                    {
                        Ok(unsent) => {
                            if !unsent.is_empty() {
                                append_dedup_outputs(&mut pending_pre_outputs, unsent);
                            }
                        }
                        Err(e) => {
                            if !w_closed.load(Ordering::Acquire) {
                                let _ = w_err_tx.send(SessionEvent::StreamClosed(format!(
                                    "MiniCPM-o 补发工具回执失败: {e}"
                                )));
                            }
                            break;
                        }
                    }
                    continue;
                }

                tokio::select! {
                    biased;
                    cmd = cmd_rx.recv() => {
                        match cmd {
                            Some(OutboundCmd::StartTurn { .. }) => {
                                preserve_turn_outputs(pending_turn.take(), &mut pending_pre_outputs);
                                pending_continuation = None;
                                if let Ok(mut at) = w_active_turn.lock() {
                                    if let Some(cur) = at.as_mut() {
                                        cur.cancelled = true;
                                    }
                                }
                                pending_turn = cmd;
                                continue;
                            }
                            Some(OutboundCmd::ContinueUnit { turn }) => {
                                if pending_turn.is_none() {
                                    pending_continuation = Some(turn);
                                }
                                continue;
                            }
                            Some(OutboundCmd::DeliverOutputsOnly(outputs)) => {
                                // P0-03 Path A: queue outputs without transmitting while shielded or busy
                                if is_privacy_shielded()
                                    || w_unit_in_flight.load(Ordering::Acquire)
                                    || pending_turn.is_some()
                                {
                                    append_dedup_outputs(&mut pending_pre_outputs, outputs);
                                    continue;
                                }
                                match transmit_tool_outputs(
                                    &mut ws_sink,
                                    outputs,
                                    &w_completed_ids,
                                    &mut replied_call_ids,
                                    &is_privacy_shielded,
                                ).await {
                                    Ok(unsent) => {
                                        if !unsent.is_empty() {
                                            append_dedup_outputs(&mut pending_pre_outputs, unsent);
                                        }
                                    }
                                    Err(e) => {
                                        if !w_closed.load(Ordering::Acquire) {
                                            let _ = w_err_tx.send(SessionEvent::StreamClosed(
                                                format!("MiniCPM-o 纯工具回执发送失败: {e}"),
                                            ));
                                        }
                                        break;
                                    }
                                }
                            }
                            Some(OutboundCmd::Cancel) => {
                                preserve_turn_outputs(pending_turn.take(), &mut pending_pre_outputs);
                                pending_continuation = None;
                                if let Ok(mut at) = w_active_turn.lock() {
                                    if let Some(cur) = at.as_mut() {
                                        cur.cancelled = true;
                                    }
                                }
                            }
                            Some(OutboundCmd::Close) | None => {
                                let _ = tokio::time::timeout(Duration::from_millis(120), ws_sink.close()).await;
                                break;
                            }
                        }
                    }
                    _ = w_unit_notify.notified() => {
                        continue;
                    }
                    _ = tokio::time::sleep(Duration::from_millis(80)) => {
                        continue;
                    }
                }
            }
            w_closed.store(true, Ordering::Release);
        });

        // Reader task
        let r_closed = closed.clone();
        let r_close_notify = close_notify.clone();
        let r_active_turn = active_turn.clone();
        let r_completed_ids = completed_call_ids.clone();
        let r_sent_turns = sent_unit_turns.clone();
        let r_unit_in_flight = unit_in_flight.clone();
        let r_unit_notify = unit_done_notify.clone();
        let r_cmd_tx = cmd_tx.clone();

        let reader_handle = tokio::spawn(async move {
            // Start from 0 so Turn 1 honestly includes the initial system prompt + tools KV tokens.
            let mut parser = MiniCpmUnitParser::with_initial_kv(0);
            loop {
                let msg_opt = tokio::select! {
                    biased;
                    _ = r_close_notify.notified() => {
                        break;
                    }
                    m = ws_source.next() => m,
                };
                let Some(msg_res) = msg_opt else {
                    break;
                };
                match msg_res {
                    Ok(Message::Text(txt)) => {
                        let Ok(val) = serde_json::from_str::<Value>(&txt) else {
                            continue;
                        };
                        let t = val.get("type").and_then(|x| x.as_str()).unwrap_or("");
                        match t {
                            "response.unit.started" => {
                                let bound = r_sent_turns.lock().ok().and_then(|mut q| q.pop_front());
                                parser.bind_unit_turn(bound);
                                // P1-05: emit real server-side progress so Runner marks first_event_received
                                // without extending turn_hard_deadline.
                                let is_cancelled = r_active_turn
                                    .lock()
                                    .ok()
                                    .and_then(|g| g.as_ref().map(|a| a.cancelled))
                                    .unwrap_or(false);
                                if !is_cancelled && bound.is_some() {
                                    if event_tx
                                        .send(SessionEvent::TurnProgress { turn: bound })
                                        .is_err()
                                    {
                                        return;
                                    }
                                }
                            }
                            "response.unit.metrics" => {
                                tracing::debug!(
                                    target: "minicpm_wire",
                                    "UNIT_METRICS turn={:?} end_reason={:?} open_calls={} done_calls={} spoken_len={}",
                                    parser.current_turn(),
                                    parser.non_spoken_end_reason,
                                    parser.call_origins.len(),
                                    parser.completed_calls.len(),
                                    parser.spoken_buf.len()
                                );
                                // P1-04: settle active_turn (matching completed turn only) and enqueue
                                // continuation BEFORE releasing `unit_in_flight` to Writer!
                                let action = {
                                    let (is_cancelled, cont_count) = r_active_turn
                                        .lock()
                                        .ok()
                                        .and_then(|g| {
                                            g.as_ref()
                                                .map(|a| (a.cancelled, a.continuation_count))
                                        })
                                        .unwrap_or((false, 0));
                                    let completed_unit_turn = parser.current_turn();
                                    let act = parser.finish_unit(&val, is_cancelled, cont_count);
                                    if !matches!(act, UnitCompletionAction::NeedContinuation { .. })
                                    {
                                        if let Ok(mut at) = r_active_turn.lock() {
                                            let matches_completed = match (at.as_ref(), completed_unit_turn) {
                                                (Some(cur), Some(done_t)) => cur.turn == done_t,
                                                (Some(_), None) => true,
                                                (None, _) => false,
                                            };
                                            if matches_completed {
                                                *at = None;
                                            }
                                        }
                                    }
                                    act
                                };

                                match action {
                                    UnitCompletionAction::NeedContinuation { turn } => {
                                        let _ = r_cmd_tx.send(OutboundCmd::ContinueUnit { turn });
                                        r_unit_in_flight.store(false, Ordering::Release);
                                        r_unit_notify.notify_one();
                                    }
                                    UnitCompletionAction::EmitEvents(evs) => {
                                        r_unit_in_flight.store(false, Ordering::Release);
                                        r_unit_notify.notify_one();
                                        for ev in evs {
                                            if event_tx.send(ev).is_err() {
                                                return;
                                            }
                                        }
                                    }
                                    UnitCompletionAction::IgnoreCancelled => {
                                        r_unit_in_flight.store(false, Ordering::Release);
                                        r_unit_notify.notify_one();
                                    }
                                }
                            }
                            "session.closed" => {
                                r_unit_in_flight.store(false, Ordering::Release);
                                r_unit_notify.notify_one();
                                if !r_closed.load(Ordering::Acquire) {
                                    let reason = val
                                        .get("reason")
                                        .and_then(|r| r.as_str())
                                        .unwrap_or("服务端关闭会话");
                                    let _ = event_tx.send(SessionEvent::StreamClosed(format!(
                                        "MiniCPM-o session.closed: {reason}"
                                    )));
                                }
                                break;
                            }
                            _ => {
                                let is_cancelled = r_active_turn
                                    .lock()
                                    .ok()
                                    .and_then(|g| g.as_ref().map(|a| a.cancelled))
                                    .unwrap_or(false);
                                let mid_evs = parser.handle_mid_unit_event(
                                    &val,
                                    is_cancelled,
                                    &r_completed_ids,
                                );
                                for ev in mid_evs {
                                    if event_tx.send(ev).is_err() {
                                        return;
                                    }
                                }
                            }
                        }
                    }
                    Ok(Message::Close(frame)) => {
                        r_unit_in_flight.store(false, Ordering::Release);
                        r_unit_notify.notify_one();
                        if !r_closed.load(Ordering::Acquire) {
                            let detail = frame
                                .map(|f| format!("code={} reason={}", f.code, f.reason))
                                .unwrap_or_else(|| "服务端关闭连接".to_string());
                            let _ = event_tx.send(SessionEvent::StreamClosed(detail));
                        }
                        break;
                    }
                    Ok(Message::Ping(_))
                    | Ok(Message::Pong(_))
                    | Ok(Message::Binary(_))
                    | Ok(Message::Frame(_)) => {}
                    Err(e) => {
                        r_unit_in_flight.store(false, Ordering::Release);
                        r_unit_notify.notify_one();
                        if !r_closed.load(Ordering::Acquire) {
                            let _ = event_tx.send(SessionEvent::StreamClosed(format!(
                                "MiniCPM-o WebSocket 读取异常: {e}"
                            )));
                        }
                        break;
                    }
                }
            }
            r_closed.store(true, Ordering::Release);
        });

        Ok((
            Self {
                cmd_tx,
                latest_cached_frame,
                privacy_shield_slot,
                active_turn,
                closed,
                close_notify,
                writer_handle: Mutex::new(Some(writer_handle)),
                reader_handle: Mutex::new(Some(reader_handle)),
            },
            event_rx,
        ))
    }

    fn latest_frame_or_err(&self) -> Result<String, String> {
        self.latest_cached_frame
            .lock()
            .unwrap()
            .clone()
            .filter(|s| !s.is_empty())
            .ok_or_else(|| "尚未采集到可用屏幕画面".to_string())
    }
}

#[async_trait]
impl ModelSession for MiniCpmDuplexSession {
    fn protocol_id(&self) -> &'static str {
        "minicpm-o-fc-duplex"
    }

    async fn push_frame(&self, frame_jpeg_b64: String, _is_keyframe: bool) -> Result<(), String> {
        if self.closed.load(Ordering::Acquire) {
            return Err("MiniCPM-o WebSocket 会话已关闭".to_string());
        }
        let capped = decode_and_cap_b64(&frame_jpeg_b64)?;
        *self.latest_cached_frame.lock().unwrap() = Some(capped);
        Ok(())
    }

    async fn clear_cached_frame(&self) {
        *self.latest_cached_frame.lock().unwrap() = None;
    }

    fn bind_privacy_shield_flag(&self, flag: Arc<AtomicBool>) {
        if let Ok(mut g) = self.privacy_shield_slot.lock() {
            *g = Some(flag);
        }
    }

    async fn send_user_text(
        &self,
        text: String,
        trigger_response: bool,
        turn: TurnContext,
    ) -> Result<(), String> {
        if self.closed.load(Ordering::Acquire) {
            return Err("MiniCPM-o WebSocket 会话已关闭".to_string());
        }
        if trigger_response {
            let frame_b64 = self.latest_frame_or_err()?;
            self.cmd_tx
                .send(OutboundCmd::StartTurn {
                    tool_outputs: Vec::new(),
                    visual_b64: frame_b64,
                    user_text: text,
                    turn,
                })
                .map_err(|_| "发送 MiniCPM-o 回合失败：通道已关闭".to_string())?;
        }
        Ok(())
    }

    async fn send_tool_results(
        &self,
        results: Vec<ToolResultPayload>,
        visual_frame_b64: String,
        roi_image_b64: Option<String>,
        next_turn_note: String,
        turn: TurnContext,
    ) -> Result<(), String> {
        if self.closed.load(Ordering::Acquire) {
            return Err("MiniCPM-o WebSocket 会话已关闭".to_string());
        }
        let visual = roi_image_b64.unwrap_or(visual_frame_b64);
        let note = if next_turn_note.trim().is_empty() {
            "以上是上一步工具执行回执与最新桌面画面，请继续调用工具推进任务。".to_string()
        } else {
            next_turn_note
        };
        self.cmd_tx
            .send(OutboundCmd::StartTurn {
                tool_outputs: results,
                visual_b64: visual,
                user_text: note,
                turn,
            })
            .map_err(|_| "发送 MiniCPM-o 工具结果失败：通道已关闭".to_string())?;
        Ok(())
    }

    async fn deliver_tool_outputs_only(&self, results: Vec<ToolResultPayload>) -> Result<(), String> {
        if results.is_empty() {
            return Ok(());
        }
        if self.closed.load(Ordering::Acquire) {
            return Err("MiniCPM-o WebSocket 会话已关闭".to_string());
        }
        self.cmd_tx
            .send(OutboundCmd::DeliverOutputsOnly(results))
            .map_err(|_| "补发 MiniCPM-o 工具回执失败：通道已关闭".to_string())?;
        Ok(())
    }

    async fn interrupt(&self) -> Result<(), String> {
        if let Ok(mut at) = self.active_turn.lock() {
            if let Some(cur) = at.as_mut() {
                cur.cancelled = true;
            }
        }
        if !self.closed.load(Ordering::Acquire) {
            let _ = self.cmd_tx.send(OutboundCmd::Cancel);
        }
        Ok(())
    }

    async fn close(&self) -> Result<(), String> {
        self.closed.store(true, Ordering::Release);
        let _ = self.cmd_tx.send(OutboundCmd::Close);
        self.close_notify.notify_waiters();

        let wh = self.writer_handle.lock().ok().and_then(|mut g| g.take());
        let rh = self.reader_handle.lock().ok().and_then(|mut g| g.take());
        if let Some(mut handle) = wh {
            if tokio::time::timeout(Duration::from_millis(350), &mut handle)
                .await
                .is_err()
            {
                handle.abort();
            }
        }
        if let Some(mut handle) = rh {
            if tokio::time::timeout(Duration::from_millis(350), &mut handle)
                .await
                .is_err()
            {
                handle.abort();
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::Action;

    #[test]
    fn session_init_places_tools_under_system_and_disables_audio() {
        let init = build_session_init_payload("系统提示");
        assert_eq!(init["type"], "session.init");
        assert_eq!(init["payload"]["fc_duplex"], true);
        assert_eq!(init["payload"]["generate_audio"], false);
        assert!(init["payload"].get("tools").is_none());
        let tools = init["payload"]["system"]["tools"].as_array().unwrap();
        assert_eq!(tools.len(), 11);
        assert_eq!(tools[0]["type"], "function");
        assert!(tools[0]["function"]["name"].is_string());
    }

    #[test]
    fn unit_parser_handles_budget_reached_continuation_and_tool_done() {
        let mut parser = MiniCpmUnitParser::with_initial_kv(1950);
        let completed = Arc::new(Mutex::new(HashSet::new()));
        let turn = TurnContext {
            revision: 3,
            turn_id: 7,
        };

        // Unit 1 hits budget_reached before tool_call.done
        parser.bind_unit_turn(Some(turn));
        let _ = parser.handle_mid_unit_event(
            &json!({"type":"response.tool_call.begin","tool_call_id":"tc_000001"}),
            false,
            &completed,
        );
        let _ = parser.handle_mid_unit_event(
            &json!({"type":"response.non_spoken.end","reason":"budget_reached"}),
            false,
            &completed,
        );
        let act1 =
            parser.finish_unit(&json!({"kv_cache_length": 2060, "vision_tokens": 64}), false, 0);
        assert!(matches!(act1, UnitCompletionAction::NeedContinuation { turn: t } if t == turn));
        assert!(!completed.lock().unwrap().contains("tc_000001"));

        // Unit 2 completes tool_call.done
        parser.bind_unit_turn(Some(turn));
        let _ = parser.handle_mid_unit_event(
            &json!({
                "type": "response.tool_call.done",
                "tool_call_id": "tc_000001",
                "call": {
                    "name": "click",
                    "arguments": { "x": 500, "y": 500, "reason": "点击中心" }
                }
            }),
            false,
            &completed,
        );
        let _ = parser.handle_mid_unit_event(
            &json!({"type":"response.non_spoken.end","reason":"eos"}),
            false,
            &completed,
        );
        assert!(completed.lock().unwrap().contains("tc_000001"));

        let act2 =
            parser.finish_unit(&json!({"kv_cache_length": 2110, "vision_tokens": 64}), false, 1);
        match act2 {
            UnitCompletionAction::EmitEvents(evs) => {
                assert_eq!(evs.len(), 1);
                match &evs[0] {
                    SessionEvent::ToolCallsBatch {
                        calls,
                        turn: emitted_turn,
                        usage,
                        ..
                    } => {
                        assert_eq!(*emitted_turn, Some(turn));
                        assert_eq!(calls.len(), 1);
                        assert_eq!(calls[0].call_id, "tc_000001");
                        assert!(matches!(calls[0].action, Action::Click { x, y, .. } if (x - 500.0).abs() < 0.01 && (y - 500.0).abs() < 0.01));
                        assert!(usage.is_some());
                    }
                    other => panic!("unexpected event: {other:?}"),
                }
            }
            other => panic!("expected EmitEvents, got {other:?}"),
        }
    }

    #[test]
    fn cross_unit_tool_call_started_in_turn_a_never_adopts_turn_b_revision() {
        // P0-02 regression: A.started -> tc_01.begin -> budget_reached -> metrics
        // -> Cancel -> B.started -> tc_01.done -> metrics
        let mut parser = MiniCpmUnitParser::with_initial_kv(1000);
        let completed = Arc::new(Mutex::new(HashSet::new()));
        let turn_a = TurnContext {
            revision: 10,
            turn_id: 1,
        };
        let turn_b = TurnContext {
            revision: 11,
            turn_id: 2,
        };

        // Turn A begins tc_01 and hits budget_reached
        parser.bind_unit_turn(Some(turn_a));
        let _ = parser.handle_mid_unit_event(
            &json!({"type":"response.tool_call.begin","tool_call_id":"tc_01"}),
            false,
            &completed,
        );
        let _ = parser.handle_mid_unit_event(
            &json!({"type":"response.non_spoken.end","reason":"budget_reached"}),
            false,
            &completed,
        );
        let _ = parser.finish_unit(&json!({"kv_cache_length": 1100, "vision_tokens": 64}), true, 0);

        // User steered -> Turn B begins, server finishes stale tc_01 inside Turn B's unit!
        parser.bind_unit_turn(Some(turn_b));
        let _ = parser.handle_mid_unit_event(
            &json!({
                "type": "response.tool_call.done",
                "tool_call_id": "tc_01",
                "call": { "name": "click", "arguments": { "x": 500, "y": 500 } }
            }),
            false,
            &completed,
        );
        let act =
            parser.finish_unit(&json!({"kv_cache_length": 1150, "vision_tokens": 64}), false, 0);
        match act {
            UnitCompletionAction::EmitEvents(evs) => {
                // Must NEVER adopt turn_b! Must remain bound to turn_a AND emit RecoverableError resync.
                assert!(matches!(
                    &evs[0],
                    SessionEvent::ToolCallsBatch { turn: Some(t), .. } if *t == turn_a
                ));
                assert!(evs
                    .iter()
                    .any(|e| matches!(e, SessionEvent::RecoverableError(_))));
            }
            other => panic!("expected EmitEvents with stale turn_a + resync, got {other:?}"),
        }
    }

    #[test]
    fn xml_tool_call_fallback_parses_params() {
        let xml = r#"<function name="click"><param name="x">320</param><param name="y">480</param><param name="reason">打开按钮</param></function>"#;
        let (name, args_json) = parse_xml_tool_call_fallback(xml).unwrap();
        assert_eq!(name, "click");
        let (act, reason) = parse_action_from_tool_call(&name, &args_json).unwrap();
        assert_eq!(reason, "打开按钮");
        assert!(matches!(act, Action::Click { x, y, .. } if (x - 320.0).abs() < 0.01 && (y - 480.0).abs() < 0.01));
    }

    #[test]
    fn cancelled_turn_still_emits_completed_tool_call_with_old_turn_context() {
        let mut parser = MiniCpmUnitParser::with_initial_kv(1000);
        let completed = Arc::new(Mutex::new(HashSet::new()));
        let stale_turn = TurnContext {
            revision: 1,
            turn_id: 2,
        };
        parser.bind_unit_turn(Some(stale_turn));
        let _ = parser.handle_mid_unit_event(
            &json!({"type":"response.tool_call.begin","tool_call_id":"tc_000009"}),
            true,
            &completed,
        );
        let _ = parser.handle_mid_unit_event(
            &json!({
                "type": "response.tool_call.done",
                "tool_call_id": "tc_000009",
                "call": { "name": "wait", "arguments": { "ms": 800 } }
            }),
            true,
            &completed,
        );
        let act = parser.finish_unit(&json!({"kv_cache_length": 1050}), true, 0);
        match act {
            UnitCompletionAction::EmitEvents(evs) => {
                assert!(matches!(
                    &evs[0],
                    SessionEvent::ToolCallsBatch { turn: Some(t), .. } if *t == stale_turn
                ));
            }
            other => panic!("expected stale ToolCallsBatch for cancellation pairing, got {other:?}"),
        }
    }

    #[test]
    fn cancelled_multi_unit_and_kv_shrink_still_report_usage() {
        let mut parser = MiniCpmUnitParser::with_initial_kv(8000);
        let turn = TurnContext {
            revision: 4,
            turn_id: 1,
        };
        parser.bind_unit_turn(Some(turn));
        // KV shrunk from 8000 -> 4000 and turn was cancelled before tool_call.done
        let act =
            parser.finish_unit(&json!({"kv_cache_length": 4000, "vision_tokens": 64}), true, 0);
        assert_eq!(parser.last_kv_cache_len, 4000);
        match act {
            UnitCompletionAction::EmitEvents(evs) => {
                assert!(matches!(
                    &evs[0],
                    SessionEvent::Usage(TokenUsage {
                        input_tokens: 64,
                        ..
                    })
                ));
            }
            other => panic!("expected Usage event on cancel after KV shrink, got {other:?}"),
        }
    }

    #[test]
    fn open_tool_call_and_spoken_first_unit_continue_in_same_turn() {
        let mut parser = MiniCpmUnitParser::with_initial_kv(1000);
        let completed = Arc::new(Mutex::new(HashSet::new()));
        let turn = TurnContext {
            revision: 6,
            turn_id: 1,
        };

        // Unit 0: model speaks first without starting tool_call yet -> should continue in turn_id=1
        parser.bind_unit_turn(Some(turn));
        let _ = parser.handle_mid_unit_event(
            &json!({"type":"response.spoken.delta","steps":[{"kind":"text","text":"好的，我来打开计算器"}]}),
            false,
            &completed,
        );
        let _ = parser.handle_mid_unit_event(
            &json!({"type":"response.non_spoken.end","reason":"listen"}),
            false,
            &completed,
        );
        let act0 = parser.finish_unit(&json!({"kv_cache_length": 1050, "vision_tokens": 64}), false, 0);
        assert!(matches!(act0, UnitCompletionAction::NeedContinuation { turn: t } if t == turn));

        // Unit 1: tool_call.begin opens, unit ends WITHOUT budget_reached -> MUST continue, NOT TurnFinished!
        parser.bind_unit_turn(Some(turn));
        let _ = parser.handle_mid_unit_event(
            &json!({"type":"response.tool_call.begin","tool_call_id":"tc_open_1"}),
            false,
            &completed,
        );
        let act1 = parser.finish_unit(&json!({"kv_cache_length": 1100, "vision_tokens": 64}), false, 1);
        assert!(matches!(act1, UnitCompletionAction::NeedContinuation { turn: t } if t == turn));

        // Unit 2: tool_call.done completes cleanly inside the SAME turn_id=1!
        parser.bind_unit_turn(Some(turn));
        let _ = parser.handle_mid_unit_event(
            &json!({
                "type": "response.tool_call.done",
                "tool_call_id": "tc_open_1",
                "call": { "name": "press_key", "arguments": { "keys": ["Win"] } }
            }),
            false,
            &completed,
        );
        let act2 = parser.finish_unit(&json!({"kv_cache_length": 1130, "vision_tokens": 64}), false, 2);
        match act2 {
            UnitCompletionAction::EmitEvents(evs) => {
                assert_eq!(evs.len(), 1);
                assert!(matches!(
                    &evs[0],
                    SessionEvent::ToolCallsBatch { turn: Some(t), .. } if *t == turn
                ));
            }
            other => panic!("expected ToolCallsBatch in turn_id=1, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn send_ws_frame_blocks_privacy_and_oversized_payloads() {
        #[derive(Default)]
        struct MockSink(Vec<Message>);
        impl futures_util::Sink<Message> for MockSink {
            type Error = String;
            fn poll_ready(
                self: std::pin::Pin<&mut Self>,
                _cx: &mut std::task::Context<'_>,
            ) -> std::task::Poll<Result<(), Self::Error>> {
                std::task::Poll::Ready(Ok(()))
            }
            fn start_send(
                mut self: std::pin::Pin<&mut Self>,
                item: Message,
            ) -> Result<(), Self::Error> {
                self.0.push(item);
                Ok(())
            }
            fn poll_flush(
                self: std::pin::Pin<&mut Self>,
                _cx: &mut std::task::Context<'_>,
            ) -> std::task::Poll<Result<(), Self::Error>> {
                std::task::Poll::Ready(Ok(()))
            }
            fn poll_close(
                self: std::pin::Pin<&mut Self>,
                _cx: &mut std::task::Context<'_>,
            ) -> std::task::Poll<Result<(), Self::Error>> {
                std::task::Poll::Ready(Ok(()))
            }
        }

        let mut sink = MockSink::default();
        let shield_on = || true;
        let err = send_ws_frame(&mut sink, "{}".to_string(), &shield_on)
            .await
            .unwrap_err();
        assert_eq!(err, WsSendError::PrivacyBlocked);
        assert!(sink.0.is_empty());

        let shield_off = || false;
        let huge = "x".repeat(MAX_WS_TEXT_FRAME_BYTES + 10);
        let err2 = send_ws_frame(&mut sink, huge, &shield_off)
            .await
            .unwrap_err();
        assert!(matches!(err2, WsSendError::FrameTooLarge(_)));
        assert!(sink.0.is_empty());

        send_ws_frame(&mut sink, "{\"ok\":true}".to_string(), &shield_off)
            .await
            .unwrap();
        assert_eq!(sink.0.len(), 1);
    }
}
