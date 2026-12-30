use async_trait::async_trait;
use base64::engine::general_purpose::STANDARD as BASE64;
use base64::Engine;
use futures_util::{SinkExt, StreamExt};
use serde_json::{json, Value};
use std::collections::{HashMap, HashSet};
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

/// Official MiniCPM-o 5.5 `mode=omni` audio is 16kHz mono float32 LE (64,000 bytes/sec = 85,336B base64).
/// Keeping JPEG <= 120,000 raw bytes (~160,000B base64) ensures `input.append` stays comfortably under 255KB.
const MAX_MINICPM_JPEG_BYTES: usize = 120_000;
const MAX_WS_TEXT_FRAME_BYTES: usize = 255_000;
const FIXED_CANVAS_MAX_DIM: u32 = 960;
/// Maximum automatic follow-up units when MiniCPM-o keeps streaming an open tool call,
/// thinking span, or `budget_reached` across multiple 1s duplex units.
const MAX_CONTINUATION_UNITS: u8 = 12;

#[derive(Debug, Clone)]
struct NormalizedFrame {
    b64: String,
    dim: (u32, u32),
}

enum OutboundCmd {
    StartTurn {
        tool_outputs: Vec<ToolResultPayload>,
        /// Pre-normalized frame (when already normalized in `push_frame` / `send_tool_results`),
        /// avoiding redundant JPEG decode/re-encode on every send (P2-01).
        visual: NormalizedFrame,
        user_text: String,
        turn: TurnContext,
    },
    ContinueUnit {
        turn: TurnContext,
        pre_outputs: Vec<ToolResultPayload>,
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
    fallback_visual: NormalizedFrame,
}

#[derive(Debug, Clone)]
struct SentUnit {
    turn: TurnContext,
    #[allow(dead_code)]
    continuation: bool,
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

/// Official MiniCPM-o 5.5 1.0s silence: 16kHz mono float32 little-endian = 16000 * 4 = 64,000 zero bytes.
fn silence_float32_1s_b64() -> &'static str {
    static ONCE: std::sync::OnceLock<String> = std::sync::OnceLock::new();
    ONCE.get_or_init(|| BASE64.encode(vec![0u8; 64_000])).as_str()
}

/// Computes a stable fixed session canvas (even dimensions, max side <= 960) from the first frame.
fn compute_fixed_canvas(w: u32, h: u32) -> (u32, u32) {
    let w = w.max(64);
    let h = h.max(64);
    let max_side = w.max(h);
    if max_side <= FIXED_CANVAS_MAX_DIM {
        return ((w & !1).max(64), (h & !1).max(64));
    }
    let scale = FIXED_CANVAS_MAX_DIM as f64 / max_side as f64;
    let nw = (((w as f64 * scale).round() as u32) & !1).max(64);
    let nh = (((h as f64 * scale).round() as u32) & !1).max(64);
    (nw, nh)
}

/// Encodes any JPEG onto a fixed `(target_w, target_h)` canvas (letterboxing cleanly if aspect ratio
/// differs, e.g. ROI zoom crops) and caps raw bytes <= `MAX_MINICPM_JPEG_BYTES` ONLY by tuning
/// quality — NEVER changing pixel resolution mid-session (official `mode=omni` requirement).
fn normalize_jpeg_to_fixed_canvas(
    jpeg_bytes: &[u8],
    canvas_slot: &Arc<Mutex<Option<(u32, u32)>>>,
) -> Result<(Vec<u8>, (u32, u32)), String> {
    let img = image::load_from_memory_with_format(jpeg_bytes, image::ImageFormat::Jpeg)
        .map_err(|e| format!("无法解码 JPEG 进行固定画布规范化: {e}"))?;
    let (src_w, src_h) = (img.width(), img.height());

    let (target_w, target_h) = {
        let mut guard = canvas_slot.lock().unwrap();
        if let Some(dim) = *guard {
            dim
        } else {
            let dim = compute_fixed_canvas(src_w, src_h);
            *guard = Some(dim);
            dim
        }
    };

    // Fast path: already matches exact session canvas and byte budget.
    if src_w == target_w && src_h == target_h && jpeg_bytes.len() <= MAX_MINICPM_JPEG_BYTES {
        return Ok((jpeg_bytes.to_vec(), (target_w, target_h)));
    }

    // Fit onto exact `(target_w, target_h)` canvas (preserving aspect ratio with dark letterbox if needed).
    let rgb = if src_w == target_w && src_h == target_h {
        img.into_rgb8()
    } else {
        let scale = (target_w as f64 / src_w.max(1) as f64)
            .min(target_h as f64 / src_h.max(1) as f64);
        let fit_w = ((src_w as f64 * scale).round() as u32).clamp(1, target_w);
        let fit_h = ((src_h as f64 * scale).round() as u32).clamp(1, target_h);
        let resized = img
            .resize_exact(fit_w, fit_h, image::imageops::FilterType::Triangle)
            .into_rgb8();
        if fit_w == target_w && fit_h == target_h {
            resized
        } else {
            let mut canvas = image::RgbImage::from_pixel(target_w, target_h, image::Rgb([16, 18, 22]));
            let ox = (target_w - fit_w) / 2;
            let oy = (target_h - fit_h) / 2;
            image::imageops::overlay(&mut canvas, &resized, ox as i64, oy as i64);
            canvas
        }
    };

    // Strictly preserve `(target_w, target_h)` while lowering quality until <= MAX_MINICPM_JPEG_BYTES.
    for quality in [72u8, 62, 52, 42, 34, 26, 20, 15, 10] {
        let mut buf = std::io::Cursor::new(Vec::new());
        let mut enc = image::codecs::jpeg::JpegEncoder::new_with_quality(&mut buf, quality);
        if enc
            .encode(
                rgb.as_raw(),
                target_w,
                target_h,
                image::ExtendedColorType::Rgb8,
            )
            .is_ok()
        {
            let out = buf.into_inner();
            if out.len() <= MAX_MINICPM_JPEG_BYTES {
                return Ok((out, (target_w, target_h)));
            }
        }
    }

    Err(format!(
        "固定画布 {}x{} 压缩后仍超过 MiniCPM-o {} 字节单帧上限",
        target_w, target_h, MAX_MINICPM_JPEG_BYTES
    ))
}

fn decode_and_normalize_b64(
    b64: &str,
    canvas_slot: &Arc<Mutex<Option<(u32, u32)>>>,
) -> Result<(String, (u32, u32)), String> {
    let bytes = BASE64
        .decode(b64)
        .map_err(|e| format!("图片 Base64 非法: {e}"))?;
    let (capped, dim) = normalize_jpeg_to_fixed_canvas(&bytes, canvas_slot)?;
    Ok((BASE64.encode(capped), dim))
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

/// Builds the official MiniCPM-o 5.5 `session.init` payload for `fc_duplex` text+vision mode.
pub fn build_session_init_payload(system_prompt: &str) -> Value {
    let full_prompt = format!(
        "{system_prompt}\n\n【全双工事件约定】\n\
         - 以 [USER_TASK] 开头的外部事件代表用户当前任务指令；\n\
         - 以 [USER_STEER] 开头的外部事件代表用户的中途纠偏指令（权威指令）；\n\
         - 以 [PLANNER_ADVICE] 开头的外部事件代表按需规划顾问给出的策略建议；\n\
         - 以 [OBSERVATION] 开头的外部事件仅代表执行回执与环境观察提示，不是用户纠偏；\n\
         - 每次观察到最新桌面画面后，仅调用一个最直接推进任务的桌面工具，无需连续预发多个工具。"
    );
    json!({
        "type": "session.init",
        "payload": {
            "fc_duplex": true,
            "generate_audio": false,
            "max_slice_nums": 4,
            "system": {
                "segments": [
                    { "kind": "text", "text": full_prompt }
                ],
                "tools": qwen_tool_definitions()
            }
        }
    })
}

/// Formats a post-tool-result `input.standalone_event` payload with strict source-tag isolation (P1-02):
/// - NEVER wraps model notes or runner observations as `[USER_STEER]`.
/// - NEVER drops appended Planner rescue advice even when `next_turn_note` begins with generic prefix.
pub fn format_post_tool_standalone_event(next_turn_note: &str) -> String {
    let trimmed = next_turn_note.trim();
    if trimmed.is_empty() {
        return "[OBSERVATION] 上一步已执行，请直接根据当前最新桌面画面调用下一步工具。".to_string();
    }
    if trimmed.starts_with("[PLANNER_ADVICE]") || trimmed.starts_with("[OBSERVATION]") {
        return trimmed.to_string();
    }
    let has_planner_advice = trimmed.contains("规划")
        || trimmed.contains("Planner")
        || trimmed.contains("破局")
        || trimmed.contains("诊断：")
        || trimmed.contains("建议：");
    if has_planner_advice {
        return format!("[PLANNER_ADVICE] {trimmed}");
    }
    let is_short_boilerplate = (trimmed.starts_with("上一步执行完毕")
        || trimmed.starts_with("以上是上一步"))
        && trimmed.chars().count() <= 48;
    if is_short_boilerplate {
        "[OBSERVATION] 上一步已执行，请直接根据当前最新桌面画面调用下一步工具。".to_string()
    } else {
        format!("[OBSERVATION] {trimmed}")
    }
}

/// Serializes an already-normalized fixed-canvas JPEG into `input.append` without re-decoding (P2-01),
/// while still enforcing the final serialized `MAX_WS_TEXT_FRAME_BYTES` check.
fn serialize_normalized_input_append(
    input_id: &str,
    frame: &NormalizedFrame,
) -> Result<String, String> {
    let msg = json!({
        "type": "input.append",
        "input": {
            "input_id": input_id,
            "audio_base64": silence_float32_1s_b64(),
            "video_frames": [frame.b64]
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

/// Builds an `input.append` unit payload carrying 1.0s float32 silence (64,000B) + 1 fixed-canvas JPEG frame.
pub fn build_input_append_payload(
    input_id: &str,
    image_b64: &str,
    canvas_slot: &Arc<Mutex<Option<(u32, u32)>>>,
) -> Result<(String, (u32, u32)), String> {
    let (capped_b64, dim) = decode_and_normalize_b64(image_b64, canvas_slot)?;
    let frame = NormalizedFrame {
        b64: capped_b64,
        dim,
    };
    let msg = serialize_normalized_input_append(input_id, &frame)?;
    Ok((msg, dim))
}

/// Fallback XML parser in case `response.tool_call.done` (with NO server `error`) omits `call` object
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

fn has_non_empty_server_error(val: &Value) -> Option<String> {
    match val.get("error") {
        None | Some(Value::Null) => None,
        Some(Value::Bool(false)) => None,
        Some(Value::String(s)) if s.trim().is_empty() => None,
        Some(Value::String(s)) => Some(s.trim().to_string()),
        Some(other) => Some(other.to_string()),
    }
}

/// Extracts `(call_id, name, args_json)` from a non-error `response.tool_call.done` event.
pub fn extract_tool_call_done(val: &Value) -> Option<(String, String, String)> {
    if has_non_empty_server_error(val).is_some() {
        return None;
    }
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
    /// Originating `TurnContext` recorded at first `response.tool_call.begin` (P0-02).
    origin_turn: Option<TurnContext>,
}

/// Pure stateful parser for a MiniCPM-o 5.5 `fc_duplex` event stream.
#[derive(Default)]
pub struct MiniCpmUnitParser {
    current_turn: Option<TurnContext>,
    current_unit_index: Option<u64>,
    unit_settled: bool,
    accum_turn_id: Option<u64>,
    accum_input_tokens: u64,
    accum_output_tokens: u64,
    spoken_buf: String,
    unit_tool_chars: usize,
    think_in_progress: bool,
    spoken_end_reason: Option<String>,
    non_spoken_end_reason: Option<String>,
    /// Maps `call_id -> originating TurnContext` captured on first `response.tool_call.begin`.
    call_origins: HashMap<String, Option<TurnContext>>,
    completed_calls: Vec<CompletedRawCall>,
    last_kv_cache_len: u64,
}

#[derive(Debug, Clone)]
pub enum UnitCompletionAction {
    EmitEvents {
        events: Vec<SessionEvent>,
        /// Scheme B: any same-Revision pre-generated calls from a previous turn in this unit
        /// that must receive `skipped_single_action_per_turn` without execution or session rebuild.
        skip_outputs: Vec<ToolResultPayload>,
    },
    NeedContinuation {
        turn: TurnContext,
        skip_outputs: Vec<ToolResultPayload>,
    },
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

    pub fn is_unit_settled(&self) -> bool {
        self.unit_settled
    }

    /// Strict unit-identity check for `response.unit.committed` (P1-01):
    /// rejects duplicate commits and delayed commits belonging to an older `unit_index`.
    pub fn can_settle_committed(&self, ev_unit_index: Option<u64>) -> bool {
        if self.unit_settled {
            return false;
        }
        if let (Some(ev_idx), Some(cur_idx)) = (ev_unit_index, self.current_unit_index) {
            if ev_idx != cur_idx {
                tracing::warn!(
                    target: "minicpm_wire",
                    "IGNORE_STALE_COMMITTED ev_idx={} cur_idx={}",
                    ev_idx,
                    cur_idx
                );
                return false;
            }
        }
        true
    }

    pub fn bind_unit_turn(&mut self, turn: Option<TurnContext>, unit_index: Option<u64>) {
        let next_tid = turn.map(|t| t.turn_id);
        if next_tid != self.accum_turn_id {
            self.accum_turn_id = next_tid;
            self.accum_input_tokens = 0;
            self.accum_output_tokens = 0;
        }
        self.current_turn = turn;
        self.current_unit_index = unit_index;
        self.unit_settled = false;
        self.spoken_buf.clear();
        self.unit_tool_chars = 0;
        self.completed_calls.clear();
        self.spoken_end_reason = None;
        self.non_spoken_end_reason = None;
    }

    /// Updates KV-cache delta token counters from `response.unit.metrics` (stat-only, never double-settles).
    pub fn record_unit_metrics(&mut self, metrics_val: &Value) -> Option<TokenUsage> {
        let kv_now_opt = metrics_val.get("kv_cache_length").and_then(|x| x.as_u64());
        let vision_tokens = metrics_val
            .get("vision_tokens")
            .and_then(|x| x.as_u64())
            .unwrap_or(0);
        let est_out_chars = (self.spoken_buf.chars().count() + self.unit_tool_chars / 2) as u64;

        let mut delta_in = 0u64;
        let mut delta_out = 0u64;
        if let Some(kv_now) = kv_now_opt {
            if kv_now >= self.last_kv_cache_len {
                let kv_delta = kv_now - self.last_kv_cache_len;
                self.last_kv_cache_len = kv_now;
                if kv_delta > 0 {
                    delta_out = est_out_chars.clamp(1, kv_delta);
                    delta_in = kv_delta.saturating_sub(delta_out).max(vision_tokens);
                }
            } else {
                // KV cache compacted/shrunk -> reset baseline and record conservative floor.
                self.last_kv_cache_len = kv_now;
                if vision_tokens > 0 || est_out_chars > 0 {
                    delta_in = vision_tokens;
                    delta_out = est_out_chars;
                }
            }
        }

        let metrics_unit_idx = metrics_val.get("unit_index").and_then(|x| x.as_u64());
        let matches_active_unsettled = !self.unit_settled
            && match (metrics_unit_idx, self.current_unit_index) {
                (Some(m_idx), Some(c_idx)) => m_idx == c_idx,
                _ => true,
            };

        if delta_in > 0 || delta_out > 0 {
            if !matches_active_unsettled {
                // Unit was already committed (or metrics belongs to an earlier unit) ->
                // emit incremental Usage directly without touching the active unit's state.
                return Some(TokenUsage {
                    input_tokens: delta_in,
                    output_tokens: delta_out,
                });
            }
            self.accum_input_tokens = self.accum_input_tokens.saturating_add(delta_in);
            self.accum_output_tokens = self.accum_output_tokens.saturating_add(delta_out);
        }
        None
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
            "response.spoken.end" => {
                if let Some(reason) = val.get("reason").and_then(|r| r.as_str()) {
                    self.spoken_end_reason = Some(reason.to_string());
                }
            }
            "response.think.begin" => {
                self.think_in_progress = true;
            }
            "response.think.end" => {
                self.think_in_progress = false;
            }
            "response.tool_call.begin" => {
                if let Some(cid) = extract_call_id(val) {
                    self.call_origins.entry(cid.clone()).or_insert(self.current_turn);
                    tracing::info!(
                        target: "minicpm_wire",
                        "CALL_BEGIN cid={} origin={:?} unit_idx={:?}",
                        cid,
                        self.call_origins.get(&cid).copied().flatten(),
                        self.current_unit_index
                    );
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
                // Step 1: Always extract call_id and clear open origin state first (prevents ghost open calls!)
                let Some(cid) = extract_call_id(val) else {
                    return out;
                };
                let recorded_origin = self.call_origins.remove(&cid);

                // Step 2: Official protocol rule — if server reports `done.error`, server already
                // synthesized the error result; client MUST NOT execute and MUST NOT send tool_result!
                if let Some(srv_err) = has_non_empty_server_error(val) {
                    tracing::warn!(
                        target: "minicpm_wire",
                        "CALL_DONE_ERROR cid={} error={} (skipping exec and tool_result per spec)",
                        cid,
                        srv_err
                    );
                    return out;
                }

                // Step 3: Strict deduplication — never execute or reply to the same call_id twice.
                let inserted = completed_call_ids
                    .lock()
                    .ok()
                    .map(|mut set| set.insert(cid.clone()))
                    .unwrap_or(false);
                if !inserted {
                    tracing::warn!(
                        target: "minicpm_wire",
                        "CALL_DONE_DUP cid={} ignored",
                        cid
                    );
                    return out;
                }

                // Step 4: Extract tool name & args.
                // P1-03 Scenario C: if server emitted a non-error done with a valid call_id but
                // payload cannot be locally parsed, still route through MalformedAction so the
                // server receives a paired error receipt rather than leaving an unanswered call_id!
                let (name, args_json) = match extract_tool_call_done(val) {
                    Some((_, name, args_json)) => (name, args_json),
                    None => {
                        tracing::warn!(
                            target: "minicpm_wire",
                            "CALL_DONE_UNPARSEABLE cid={} -> routing as malformed for paired receipt",
                            cid
                        );
                        ("<unparseable>".to_string(), "{}".to_string())
                    }
                };

                let origin_turn = match recorded_origin {
                    Some(orig) => orig,
                    None => {
                        if !self.call_origins.is_empty() {
                            None
                        } else {
                            self.current_turn
                        }
                    }
                };
                tracing::info!(
                    target: "minicpm_wire",
                    "CALL_DONE cid={} name={} origin={:?} unit_turn={:?} open_remaining={}",
                    cid,
                    name,
                    origin_turn,
                    self.current_turn,
                    self.call_origins.len()
                );
                self.completed_calls.push(CompletedRawCall {
                    call_id: cid,
                    name,
                    args_json,
                    origin_turn,
                });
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

    /// Finalizes a unit once on `response.unit.committed` (official unit boundary) using Scheme B:
    /// - Current-turn tools are delivered immediately to Runner;
    /// - Same-Revision pre-generated tools from a previous turn are safely skipped (`skipped_single_action_per_turn`)
    ///   inside the adapter WITHOUT tearing down the WebSocket session;
    /// - Different-Revision (superseded by user steer/takeover) or unknown-origin tools are fenced & resynced.
    pub fn finish_unit(
        &mut self,
        turn_cancelled: bool,
        continuation_count: u8,
    ) -> UnitCompletionAction {
        self.unit_settled = true;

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
        let spoken_end = self.spoken_end_reason.take().unwrap_or_default();
        let non_spoken_end = self.non_spoken_end_reason.take().unwrap_or_default();
        let raw_calls = std::mem::take(&mut self.completed_calls);
        // P1-03 Scenario B: preserve skip_outputs across ALL exit branches so hitting
        // MAX_CONTINUATION_UNITS never drops paired receipts for completed pre-generated calls.
        let mut skip_outputs: Vec<ToolResultPayload> = Vec::new();

        if !raw_calls.is_empty() {
            let mut current_calls: Vec<CompletedRawCall> = Vec::new();
            let mut stale_rev_calls: Vec<CompletedRawCall> = Vec::new();
            let mut unknown_calls: Vec<CompletedRawCall> = Vec::new();

            for c in raw_calls {
                match (c.origin_turn, unit_turn) {
                    (Some(orig), Some(cur)) if orig == cur => {
                        current_calls.push(c);
                    }
                    // Scheme B: same Revision, previous turn_id -> pre-generated before seeing
                    // post-action frame! Safely skip without executing and without destroying WS!
                    (Some(orig), Some(cur)) if orig.revision == cur.revision => {
                        tracing::info!(
                            target: "minicpm_wire",
                            "SCHEME_B_SKIP_PREGEN cid={} name={} origin_turn={} current_turn={} rev={}",
                            c.call_id,
                            c.name,
                            orig.turn_id,
                            cur.turn_id,
                            cur.revision
                        );
                        skip_outputs.push(ToolResultPayload {
                            call_id: c.call_id,
                            receipt_json: "{\"ok\":false,\"code\":\"skipped_single_action_per_turn\",\"detail\":\"该工具基于上一动作前的旧画面预生成，已按单步安全策略跳过；请直接基于最新画面执行下一步\"}".to_string(),
                        });
                    }
                    // Different Revision -> user steered / took over / emergency stopped!
                    (Some(_), _) => {
                        stale_rev_calls.push(c);
                    }
                    // Unbound origin -> fail closed
                    (None, _) => {
                        unknown_calls.push(c);
                    }
                }
            }

            // Priority 1: Real Revision mismatch or unknown identity -> emit stale batch + resync
            if !stale_rev_calls.is_empty() || !unknown_calls.is_empty() {
                // P1-03 Scenario A: settle any current_calls mixed in the same contaminated unit
                // with explicit cancellation receipts so ZERO completed call_ids are leaked.
                for cur_c in current_calls {
                    skip_outputs.push(ToolResultPayload {
                        call_id: cur_c.call_id,
                        receipt_json: "{\"ok\":false,\"code\":\"cancelled_mixed_stale_unit\",\"detail\":\"同单元包含跨 Revision 遗留调用，本动作未执行并已取消，等待会话同步重建\"}".to_string(),
                    });
                }
                let usage = take_usage(&mut self.accum_input_tokens, &mut self.accum_output_tokens);
                let mut combined = stale_rev_calls;
                combined.extend(unknown_calls);
                let first_origin = combined[0].origin_turn;
                let all_same = combined.iter().all(|c| c.origin_turn == first_origin);
                let effective_turn = if all_same { first_origin } else { None };

                let mut events = build_tool_events(combined, spoken_note, effective_turn, usage);
                if !turn_cancelled {
                    events.push(SessionEvent::RecoverableError(
                        "MiniCPM-o 检测到跨 Revision 遗留工具调用，触发会话同步重建 (status=incomplete)"
                            .to_string(),
                    ));
                }
                return UnitCompletionAction::EmitEvents {
                    events,
                    skip_outputs,
                };
            }

            // Priority 2: Valid current-turn executable call(s) -> deliver to Runner immediately!
            if !current_calls.is_empty() {
                let usage = take_usage(&mut self.accum_input_tokens, &mut self.accum_output_tokens);
                let events = build_tool_events(current_calls, spoken_note, unit_turn, usage);
                tracing::info!(
                    target: "minicpm_wire",
                    "UNIT_DECISION idx={:?} turn={:?} decision=EmitToolBatch skip_pregen={} open={}",
                    self.current_unit_index,
                    unit_turn,
                    skip_outputs.len(),
                    self.call_origins.len()
                );
                return UnitCompletionAction::EmitEvents {
                    events,
                    skip_outputs,
                };
            }

            // Priority 3: ONLY same-Revision pre-generated calls completed in this unit!
            // Reply `skipped_single_action_per_turn` and continue the CURRENT turn cleanly!
            if !skip_outputs.is_empty() {
                if turn_cancelled {
                    let mut events = Vec::new();
                    if let Some(u) =
                        take_usage(&mut self.accum_input_tokens, &mut self.accum_output_tokens)
                    {
                        events.push(SessionEvent::Usage(u));
                    }
                    return UnitCompletionAction::EmitEvents {
                        events,
                        skip_outputs,
                    };
                }
                if let Some(turn) = unit_turn {
                    if continuation_count < MAX_CONTINUATION_UNITS {
                        tracing::info!(
                            target: "minicpm_wire",
                            "UNIT_DECISION idx={:?} turn={:?} decision=SkipPreGenAndContinue skipped={} open={}",
                            self.current_unit_index,
                            unit_turn,
                            skip_outputs.len(),
                            self.call_origins.len()
                        );
                        return UnitCompletionAction::NeedContinuation { turn, skip_outputs };
                    }
                }
            }
        }

        if turn_cancelled {
            let mut events = Vec::new();
            if let Some(u) = take_usage(&mut self.accum_input_tokens, &mut self.accum_output_tokens)
            {
                events.push(SessionEvent::Usage(u));
            }
            if !events.is_empty() || !skip_outputs.is_empty() {
                return UnitCompletionAction::EmitEvents {
                    events,
                    skip_outputs,
                };
            }
            return UnitCompletionAction::IgnoreCancelled;
        }

        let has_open_tool_call = !self.call_origins.is_empty();

        // Case 2: Open tool call, active think span, or `budget_reached` -> stay in SAME TurnContext!
        if has_open_tool_call || self.think_in_progress || non_spoken_end == "budget_reached" {
            if let Some(turn) = unit_turn {
                if continuation_count < MAX_CONTINUATION_UNITS {
                    tracing::info!(
                        target: "minicpm_wire",
                        "UNIT_DECISION idx={:?} turn={:?} decision=Continue(open={},think={},ns={})",
                        self.current_unit_index,
                        unit_turn,
                        has_open_tool_call,
                        self.think_in_progress,
                        non_spoken_end
                    );
                    return UnitCompletionAction::NeedContinuation { turn, skip_outputs };
                }
                if has_open_tool_call {
                    let _ = take_usage(&mut self.accum_input_tokens, &mut self.accum_output_tokens);
                    return UnitCompletionAction::EmitEvents {
                        events: vec![SessionEvent::RecoverableError(
                            "MiniCPM-o 工具调用跨单元续跑超限，触发会话同步重建 (status=incomplete)"
                                .to_string(),
                        )],
                        skip_outputs,
                    };
                }
            }
        }

        // Case 3: Official `no_action` / `listen` / `slot_end` / `slot_eos` -> allow up to 3 gentle
        // continuation units in the same TurnContext before declaring a text-only TurnFinished.
        let gentle_continue = non_spoken_end == "no_action"
            || matches!(spoken_end.as_str(), "listen" | "slot_end" | "slot_eos")
            || (non_spoken_end.is_empty() && spoken_end != "turn_eos");
        if continuation_count < 3 && gentle_continue {
            if let Some(turn) = unit_turn {
                tracing::info!(
                    target: "minicpm_wire",
                    "UNIT_DECISION idx={:?} turn={:?} decision=GentleContinue(cnt={},ns={},sp={})",
                    self.current_unit_index,
                    unit_turn,
                    continuation_count,
                    non_spoken_end,
                    spoken_end
                );
                return UnitCompletionAction::NeedContinuation { turn, skip_outputs };
            }
        }

        // Case 4: Confirmed turn finished with text only -> let Runner nudge next step (preserving skip_outputs!).
        tracing::info!(
            target: "minicpm_wire",
            "UNIT_DECISION idx={:?} turn={:?} decision=TurnFinished(ns={},sp={},spoken_len={},skip_pregen={})",
            self.current_unit_index,
            unit_turn,
            non_spoken_end,
            spoken_end,
            spoken_note.len(),
            skip_outputs.len()
        );
        let usage = take_usage(&mut self.accum_input_tokens, &mut self.accum_output_tokens);
        UnitCompletionAction::EmitEvents {
            events: vec![SessionEvent::TurnFinished {
                summary: spoken_note,
                turn: unit_turn,
                usage,
            }],
            skip_outputs,
        }
    }
}

fn build_tool_events(
    raw_calls: Vec<CompletedRawCall>,
    spoken_note: String,
    effective_turn: Option<TurnContext>,
    usage: Option<TokenUsage>,
) -> Vec<SessionEvent> {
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

    if let Some((bad_cid, bad_name, bad_err)) = malformed {
        let sibling_call_ids: Vec<String> =
            all_ids.into_iter().filter(|id| id != &bad_cid).collect();
        vec![SessionEvent::MalformedAction {
            call_id: bad_cid,
            name: bad_name,
            error: bad_err,
            sibling_call_ids,
            turn: effective_turn,
            usage,
        }]
    } else {
        vec![SessionEvent::ToolCallsBatch {
            calls: parsed,
            model_note: spoken_note,
            turn: effective_turn,
            usage,
        }]
    }
}

/// Full-duplex `MiniCPM-o` (`fc_duplex`) realtime WebSocket session implementing `ModelSession`.
/// Aligned with ModelBest `o5_5` official protocol:
/// - 16kHz mono float32 1.0s silence (`64,000` bytes) + fixed-canvas `<= 120KB` JPEG frames.
/// - `input_id`-keyed `SentUnit` correlation + `response.unit.committed` unit settlement.
/// - Scheme B isolation of same-Revision pre-generated tools without destroying the WS session.
/// - Server `tool_call.done.error` suppression, duplicate `call_id` dedup, and per-frame privacy checks.
pub struct MiniCpmDuplexSession {
    cmd_tx: mpsc::UnboundedSender<OutboundCmd>,
    latest_cached_frame: Arc<Mutex<Option<NormalizedFrame>>>,
    session_canvas: Arc<Mutex<Option<(u32, u32)>>>,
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
                                tracing::info!(
                                    target: "minicpm_wire",
                                    "SESSION_CREATED id={:?}",
                                    v.get("session_id").and_then(|x| x.as_str())
                                );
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
        let latest_cached_frame: Arc<Mutex<Option<NormalizedFrame>>> = Arc::new(Mutex::new(None));
        let session_canvas: Arc<Mutex<Option<(u32, u32)>>> = Arc::new(Mutex::new(None));
        let privacy_shield_slot: Arc<Mutex<Option<Arc<AtomicBool>>>> =
            Arc::new(Mutex::new(privacy_flag));
        let active_turn: Arc<Mutex<Option<ActiveDuplexTurn>>> = Arc::new(Mutex::new(None));
        let completed_call_ids: Arc<Mutex<HashSet<String>>> = Arc::new(Mutex::new(HashSet::new()));
        let sent_units: Arc<Mutex<HashMap<String, SentUnit>>> =
            Arc::new(Mutex::new(HashMap::new()));
        let unit_in_flight = Arc::new(AtomicBool::new(false));
        let unit_done_notify = Arc::new(Notify::new());
        let closed = Arc::new(AtomicBool::new(false));
        let close_notify = Arc::new(Notify::new());
        let unit_seq = Arc::new(AtomicU64::new(1));
        let event_seq = Arc::new(AtomicU64::new(1));

        // Writer task
        let w_closed = closed.clone();
        let w_err_tx = event_tx.clone();
        let w_priv_slot = privacy_shield_slot.clone();
        let w_latest_frame = latest_cached_frame.clone();
        let w_active_turn = active_turn.clone();
        let w_completed_ids = completed_call_ids.clone();
        let w_sent_units = sent_units.clone();
        let w_unit_in_flight = unit_in_flight.clone();
        let w_unit_notify = unit_done_notify.clone();
        let w_unit_seq = unit_seq.clone();
        let w_event_seq = event_seq.clone();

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
                            tracing::info!(
                                target: "minicpm_wire",
                                "OUT_TOOL_RESULT cid={}",
                                tr.call_id
                            );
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
                        visual,
                        user_text,
                        turn,
                    }) = pending_turn.take()
                    {
                        pending_continuation = None;
                        if is_privacy_shielded() {
                            append_dedup_outputs(&mut pending_pre_outputs, tool_outputs);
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
                                append_dedup_outputs(&mut pending_pre_outputs, unsent);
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
                            let eid = format!("ev_{}", w_event_seq.fetch_add(1, Ordering::Relaxed));
                            let ev = json!({
                                "type": "input.standalone_event",
                                "event_id": eid,
                                "content": user_text
                            });
                            match send_ws_frame(&mut ws_sink, ev.to_string(), &is_privacy_shielded)
                                .await
                            {
                                Ok(()) => {
                                    tracing::info!(
                                        target: "minicpm_wire",
                                        "OUT_STANDALONE eid={} turn={:?}",
                                        eid,
                                        turn
                                    );
                                }
                                Err(WsSendError::PrivacyBlocked) => {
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
                        let dim = visual.dim;
                        match serialize_normalized_input_append(&uid, &visual) {
                            Ok(append_msg) => {
                                if is_privacy_shielded() {
                                    continue;
                                }
                                if let Ok(mut at) = w_active_turn.lock() {
                                    *at = Some(ActiveDuplexTurn {
                                        turn,
                                        continuation_count: 0,
                                        cancelled: false,
                                        fallback_visual: visual,
                                    });
                                }
                                if let Ok(mut map) = w_sent_units.lock() {
                                    map.insert(
                                        uid.clone(),
                                        SentUnit {
                                            turn,
                                            continuation: false,
                                        },
                                    );
                                }
                                w_unit_in_flight.store(true, Ordering::Release);
                                match send_ws_frame(&mut ws_sink, append_msg, &is_privacy_shielded)
                                    .await
                                {
                                    Ok(()) => {
                                        tracing::info!(
                                            target: "minicpm_wire",
                                            "OUT_APPEND uid={} turn={:?} cont=false canvas={}x{}",
                                            uid,
                                            turn,
                                            dim.0,
                                            dim.1
                                        );
                                    }
                                    Err(WsSendError::PrivacyBlocked) => {
                                        w_unit_in_flight.store(false, Ordering::Release);
                                        if let Ok(mut map) = w_sent_units.lock() {
                                            map.remove(&uid);
                                        }
                                        if let Ok(mut at) = w_active_turn.lock() {
                                            *at = None;
                                        }
                                        continue;
                                    }
                                    Err(WsSendError::FrameTooLarge(m)) => {
                                        w_unit_in_flight.store(false, Ordering::Release);
                                        if let Ok(mut map) = w_sent_units.lock() {
                                            map.remove(&uid);
                                        }
                                        if let Ok(mut at) = w_active_turn.lock() {
                                            *at = None;
                                        }
                                        let _ = w_err_tx.send(SessionEvent::RecoverableError(m));
                                        continue;
                                    }
                                    Err(WsSendError::Transport(e)) => {
                                        w_unit_in_flight.store(false, Ordering::Release);
                                        if let Ok(mut map) = w_sent_units.lock() {
                                            map.remove(&uid);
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
                                let _ = w_err_tx.send(SessionEvent::RecoverableError(e));
                                continue;
                            }
                        }
                        continue;
                    }
                }

                // 2. Flush automatic multi-unit continuation (including Scheme B skipped outputs!)
                if pending_turn.is_none()
                    && pending_continuation.is_some()
                    && !w_unit_in_flight.load(Ordering::Acquire)
                {
                    let cont_turn = pending_continuation.take().unwrap();
                    if is_privacy_shielded() {
                        if let Ok(mut at) = w_active_turn.lock() {
                            if at.as_ref().map(|a| a.turn) == Some(cont_turn) {
                                *at = None;
                            }
                        }
                        continue;
                    }

                    // Flush any Scheme B skipped pre-generated tool outputs before sending continuation unit
                    let had_skipped_outputs = !pending_pre_outputs.is_empty();
                    if had_skipped_outputs {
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
                            Ok(unsent) if !unsent.is_empty() => {
                                append_dedup_outputs(&mut pending_pre_outputs, unsent);
                                continue;
                            }
                            Ok(_) => {
                                // Prompt the model cleanly on the exact same unit so it acts on the
                                // fresh post-action frame instead of idling in `no_action`.
                                let eid = format!(
                                    "ev_{}",
                                    w_event_seq.fetch_add(1, Ordering::Relaxed)
                                );
                                let ev = json!({
                                    "type": "input.standalone_event",
                                    "event_id": eid,
                                    "content": "[OBSERVATION] 预生成的旧工具已跳过，请直接根据当前最新桌面画面调用下一个工具继续完成任务。"
                                });
                                match send_ws_frame(
                                    &mut ws_sink,
                                    ev.to_string(),
                                    &is_privacy_shielded,
                                )
                                .await
                                {
                                    Ok(()) => {}
                                    Err(WsSendError::PrivacyBlocked) => continue,
                                    Err(WsSendError::FrameTooLarge(_)) => {}
                                    Err(WsSendError::Transport(e)) => {
                                        if !w_closed.load(Ordering::Acquire) {
                                            let _ = w_err_tx.send(SessionEvent::StreamClosed(
                                                format!("MiniCPM-o 发送续跑提示失败: {e}"),
                                            ));
                                        }
                                        break;
                                    }
                                }
                            }
                            Err(e) => {
                                if !w_closed.load(Ordering::Acquire) {
                                    let _ = w_err_tx.send(SessionEvent::StreamClosed(format!(
                                        "MiniCPM-o 发送跳过回执失败: {e}"
                                    )));
                                }
                                break;
                            }
                        }
                    }

                    let cont_frame: Option<NormalizedFrame> = {
                        let mut at_guard = w_active_turn.lock().ok();
                        match at_guard.as_mut().and_then(|g| g.as_mut()) {
                            Some(cur) if cur.turn == cont_turn && !cur.cancelled => {
                                cur.continuation_count = cur.continuation_count.saturating_add(1);
                                let fresh = w_latest_frame
                                    .lock()
                                    .ok()
                                    .and_then(|f| f.clone())
                                    .filter(|f| !f.b64.is_empty());
                                Some(fresh.unwrap_or_else(|| cur.fallback_visual.clone()))
                            }
                            _ => None,
                        }
                    };

                    if let Some(frame) = cont_frame {
                        let uid = format!("u{}", w_unit_seq.fetch_add(1, Ordering::Relaxed));
                        let dim = frame.dim;
                        match serialize_normalized_input_append(&uid, &frame) {
                            Ok(append_msg) => {
                                if is_privacy_shielded() {
                                    continue;
                                }
                                if let Ok(mut map) = w_sent_units.lock() {
                                    map.insert(
                                        uid.clone(),
                                        SentUnit {
                                            turn: cont_turn,
                                            continuation: true,
                                        },
                                    );
                                }
                                w_unit_in_flight.store(true, Ordering::Release);
                                match send_ws_frame(&mut ws_sink, append_msg, &is_privacy_shielded)
                                    .await
                                {
                                    Ok(()) => {
                                        tracing::info!(
                                            target: "minicpm_wire",
                                            "OUT_APPEND uid={} turn={:?} cont=true canvas={}x{}",
                                            uid,
                                            cont_turn,
                                            dim.0,
                                            dim.1
                                        );
                                    }
                                    Err(WsSendError::PrivacyBlocked) => {
                                        w_unit_in_flight.store(false, Ordering::Release);
                                        if let Ok(mut map) = w_sent_units.lock() {
                                            map.remove(&uid);
                                        }
                                        continue;
                                    }
                                    Err(WsSendError::FrameTooLarge(m)) => {
                                        w_unit_in_flight.store(false, Ordering::Release);
                                        if let Ok(mut map) = w_sent_units.lock() {
                                            map.remove(&uid);
                                        }
                                        tracing::warn!(target: "minicpm_wire", "续跑单元超限: {m}");
                                        continue;
                                    }
                                    Err(WsSendError::Transport(e)) => {
                                        w_unit_in_flight.store(false, Ordering::Release);
                                        if let Ok(mut map) = w_sent_units.lock() {
                                            map.remove(&uid);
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

                // 3. Flush standalone pre-outputs when idle AND NOT privacy-shielded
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
                            Some(OutboundCmd::ContinueUnit { turn, pre_outputs }) => {
                                append_dedup_outputs(&mut pending_pre_outputs, pre_outputs);
                                if pending_turn.is_none() {
                                    pending_continuation = Some(turn);
                                }
                                continue;
                            }
                            Some(OutboundCmd::DeliverOutputsOnly(outputs)) => {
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
                                // Send official session.close politely before closing WS if not shielded
                                let _ = tokio::time::timeout(
                                    Duration::from_millis(100),
                                    ws_sink.send(Message::Text(json!({"type":"session.close"}).to_string().into())),
                                )
                                .await;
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
        let r_sent_units = sent_units.clone();
        let r_unit_in_flight = unit_in_flight.clone();
        let r_unit_notify = unit_done_notify.clone();
        let r_cmd_tx = cmd_tx.clone();

        let reader_handle = tokio::spawn(async move {
            let mut parser = MiniCpmUnitParser::with_initial_kv(0);

            let settle_and_dispatch = |parser: &mut MiniCpmUnitParser| -> Vec<SessionEvent> {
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
                    let act = parser.finish_unit(is_cancelled, cont_count);
                    if !matches!(act, UnitCompletionAction::NeedContinuation { .. }) {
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
                    UnitCompletionAction::NeedContinuation { turn, skip_outputs } => {
                        let _ = r_cmd_tx.send(OutboundCmd::ContinueUnit {
                            turn,
                            pre_outputs: skip_outputs,
                        });
                        r_unit_in_flight.store(false, Ordering::Release);
                        r_unit_notify.notify_one();
                        Vec::new()
                    }
                    UnitCompletionAction::EmitEvents {
                        events,
                        skip_outputs,
                    } => {
                        if !skip_outputs.is_empty() {
                            let _ = r_cmd_tx.send(OutboundCmd::DeliverOutputsOnly(skip_outputs));
                        }
                        r_unit_in_flight.store(false, Ordering::Release);
                        r_unit_notify.notify_one();
                        events
                    }
                    UnitCompletionAction::IgnoreCancelled => {
                        r_unit_in_flight.store(false, Ordering::Release);
                        r_unit_notify.notify_one();
                        Vec::new()
                    }
                }
            };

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
                                let input_id = val
                                    .get("input_id")
                                    .and_then(|x| x.as_str())
                                    .unwrap_or("");
                                let unit_idx = val.get("unit_index").and_then(|x| x.as_u64());
                                let bound = r_sent_units
                                    .lock()
                                    .ok()
                                    .and_then(|mut map| map.remove(input_id))
                                    .map(|su| su.turn);
                                let tool_ev_summary: Vec<String> = val
                                    .get("tool_events")
                                    .and_then(|arr| arr.as_array())
                                    .map(|arr| {
                                        arr.iter()
                                            .map(|te| {
                                                let kind = te
                                                    .get("type")
                                                    .and_then(|x| x.as_str())
                                                    .unwrap_or("?");
                                                let cid = te
                                                    .get("tool_call_id")
                                                    .and_then(|x| x.as_str())
                                                    .unwrap_or("?");
                                                format!("{kind}:{cid}")
                                            })
                                            .collect()
                                    })
                                    .unwrap_or_default();
                                tracing::info!(
                                    target: "minicpm_wire",
                                    "UNIT_START uid={} idx={:?} bound={:?} tool_events={:?} standalone={:?}",
                                    input_id,
                                    unit_idx,
                                    bound,
                                    tool_ev_summary,
                                    val.get("standalone_events")
                                );
                                parser.bind_unit_turn(bound, unit_idx);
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
                            "response.unit.committed" => {
                                // P1-01: Official unit completion boundary — validate `unit_index`
                                // and settle AT MOST ONCE for the active unit.
                                let ev_unit_idx = val.get("unit_index").and_then(|x| x.as_u64());
                                if parser.can_settle_committed(ev_unit_idx) {
                                    let evs = settle_and_dispatch(&mut parser);
                                    for ev in evs {
                                        if event_tx.send(ev).is_err() {
                                            return;
                                        }
                                    }
                                }
                            }
                            "response.unit.metrics" => {
                                // P1-01: Stat-only update — NEVER settles a unit or releases
                                // `unit_in_flight`, so delayed metrics from U10 can NEVER
                                // prematurely settle U11!
                                if let Some(u) = parser.record_unit_metrics(&val) {
                                    if event_tx.send(SessionEvent::Usage(u)).is_err() {
                                        return;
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
                session_canvas,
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

    fn latest_frame_or_err(&self) -> Result<NormalizedFrame, String> {
        self.latest_cached_frame
            .lock()
            .unwrap()
            .clone()
            .filter(|f| !f.b64.is_empty())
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
        let (b64, dim) = decode_and_normalize_b64(&frame_jpeg_b64, &self.session_canvas)?;
        *self.latest_cached_frame.lock().unwrap() = Some(NormalizedFrame { b64, dim });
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
            let visual = self.latest_frame_or_err()?;
            let tagged = if text.starts_with('[') {
                text
            } else if turn.turn_id <= 1 {
                format!("[USER_TASK] {text}")
            } else {
                format!("[USER_STEER] {text}")
            };
            self.cmd_tx
                .send(OutboundCmd::StartTurn {
                    tool_outputs: Vec::new(),
                    visual,
                    user_text: tagged,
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
        let raw_visual = roi_image_b64.unwrap_or(visual_frame_b64);
        let (b64, dim) = decode_and_normalize_b64(&raw_visual, &self.session_canvas)?;
        let visual = NormalizedFrame { b64, dim };
        // P1-02: strictly isolate source tags — never wrap model notes as [USER_STEER] and never
        // drop appended Planner advice!
        let user_text = format_post_tool_standalone_event(&next_turn_note);
        self.cmd_tx
            .send(OutboundCmd::StartTurn {
                tool_outputs: results,
                visual,
                user_text,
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
    fn session_init_places_tools_under_system_disables_audio_and_sets_slices() {
        let init = build_session_init_payload("系统提示");
        assert_eq!(init["type"], "session.init");
        assert_eq!(init["payload"]["fc_duplex"], true);
        assert_eq!(init["payload"]["generate_audio"], false);
        assert_eq!(init["payload"]["max_slice_nums"], 4);
        assert!(init["payload"].get("tools").is_none());
        let tools = init["payload"]["system"]["tools"].as_array().unwrap();
        assert_eq!(tools.len(), 11);
        assert_eq!(tools[0]["type"], "function");
        assert!(tools[0]["function"]["name"].is_string());
    }

    #[test]
    fn silence_is_exact_1s_float32_and_fixed_canvas_preserves_dimensions() {
        let raw = BASE64.decode(silence_float32_1s_b64()).unwrap();
        assert_eq!(raw.len(), 64_000);

        let canvas_slot = Arc::new(Mutex::new(None));
        let make_jpg = |w: u32, h: u32| -> Vec<u8> {
            let img = image::RgbImage::from_pixel(w, h, image::Rgb([80, 120, 160]));
            let mut buf = std::io::Cursor::new(Vec::new());
            let mut enc = image::codecs::jpeg::JpegEncoder::new_with_quality(&mut buf, 75);
            enc.encode(img.as_raw(), w, h, image::ExtendedColorType::Rgb8)
                .unwrap();
            buf.into_inner()
        };

        let (j1, d1) = normalize_jpeg_to_fixed_canvas(&make_jpg(1600, 1000), &canvas_slot).unwrap();
        assert_eq!(d1, (960, 600));
        assert!(j1.len() <= MAX_MINICPM_JPEG_BYTES);

        // Subsequent ROI crop of totally different aspect ratio must still land on exact 960x600 canvas!
        let (j2, d2) = normalize_jpeg_to_fixed_canvas(&make_jpg(320, 320), &canvas_slot).unwrap();
        assert_eq!(d2, (960, 600));
        let decoded = image::load_from_memory(&j2).unwrap();
        assert_eq!((decoded.width(), decoded.height()), (960, 600));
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
        parser.bind_unit_turn(Some(turn), Some(0));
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
        let _ = parser.record_unit_metrics(&json!({"kv_cache_length": 2060, "vision_tokens": 64}));
        let act1 = parser.finish_unit(false, 0);
        assert!(matches!(act1, UnitCompletionAction::NeedContinuation { turn: t, .. } if t == turn));
        assert!(!completed.lock().unwrap().contains("tc_000001"));

        // Unit 2 completes tool_call.done
        parser.bind_unit_turn(Some(turn), Some(1));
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
        let _ = parser.record_unit_metrics(&json!({"kv_cache_length": 2110, "vision_tokens": 64}));

        let act2 = parser.finish_unit(false, 1);
        match act2 {
            UnitCompletionAction::EmitEvents { events, skip_outputs } => {
                assert!(skip_outputs.is_empty());
                assert_eq!(events.len(), 1);
                match &events[0] {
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
    fn scheme_b_skips_same_revision_pregenerated_tool_without_rebuilding_session() {
        // Reproduces real log 06:35:14 -> 06:35:15:
        // Unit 10 (Turn 3, rev 2): tc_A.done(Esc) + tc_B.begin
        // Unit 11 (Turn 4, rev 2): tc_B.done -> MUST skip tc_B and continue Turn 4 (ZERO rebuild!)
        let mut parser = MiniCpmUnitParser::with_initial_kv(1000);
        let completed = Arc::new(Mutex::new(HashSet::new()));
        let turn_3 = TurnContext {
            revision: 2,
            turn_id: 3,
        };
        let turn_4 = TurnContext {
            revision: 2,
            turn_id: 4,
        };

        parser.bind_unit_turn(Some(turn_3), Some(10));
        let _ = parser.handle_mid_unit_event(
            &json!({"type":"response.tool_call.begin","tool_call_id":"tc_A"}),
            false,
            &completed,
        );
        let _ = parser.handle_mid_unit_event(
            &json!({
                "type": "response.tool_call.done",
                "tool_call_id": "tc_A",
                "call": { "name": "press_key", "arguments": { "keys": ["Esc"] } }
            }),
            false,
            &completed,
        );
        let _ = parser.handle_mid_unit_event(
            &json!({"type":"response.tool_call.begin","tool_call_id":"tc_B"}),
            false,
            &completed,
        );
        let act_u10 = parser.finish_unit(false, 0);
        assert!(matches!(
            act_u10,
            UnitCompletionAction::EmitEvents { ref events, .. }
                if matches!(&events[0], SessionEvent::ToolCallsBatch { turn: Some(t), .. } if *t == turn_3)
        ));

        // Runner executes Esc and advances to Turn 4 (same Revision 2); server finishes tc_B in Unit 11
        parser.bind_unit_turn(Some(turn_4), Some(11));
        let _ = parser.handle_mid_unit_event(
            &json!({
                "type": "response.tool_call.done",
                "tool_call_id": "tc_B",
                "call": { "name": "press_key", "arguments": { "keys": ["Win"] } }
            }),
            false,
            &completed,
        );
        let act_u11 = parser.finish_unit(false, 0);
        match act_u11 {
            UnitCompletionAction::NeedContinuation { turn, skip_outputs } => {
                assert_eq!(turn, turn_4);
                assert_eq!(skip_outputs.len(), 1);
                assert_eq!(skip_outputs[0].call_id, "tc_B");
                assert!(skip_outputs[0]
                    .receipt_json
                    .contains("skipped_single_action_per_turn"));
            }
            other => panic!("expected Scheme B NeedContinuation with skip_outputs, got {other:?}"),
        }
    }

    #[test]
    fn cross_revision_tool_call_never_adopts_new_revision_and_triggers_resync() {
        // P0-02 regression: Rev 10 tc_01.begin -> user steer Rev 11 -> tc_01.done in Rev 11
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

        parser.bind_unit_turn(Some(turn_a), Some(0));
        let _ = parser.handle_mid_unit_event(
            &json!({"type":"response.tool_call.begin","tool_call_id":"tc_01"}),
            false,
            &completed,
        );
        let _ = parser.finish_unit(true, 0);

        parser.bind_unit_turn(Some(turn_b), Some(1));
        let _ = parser.handle_mid_unit_event(
            &json!({
                "type": "response.tool_call.done",
                "tool_call_id": "tc_01",
                "call": { "name": "click", "arguments": { "x": 500, "y": 500 } }
            }),
            false,
            &completed,
        );
        let act = parser.finish_unit(false, 0);
        match act {
            UnitCompletionAction::EmitEvents { events, .. } => {
                assert!(matches!(
                    &events[0],
                    SessionEvent::ToolCallsBatch { turn: Some(t), .. } if *t == turn_a
                ));
                assert!(events
                    .iter()
                    .any(|e| matches!(e, SessionEvent::RecoverableError(_))));
            }
            other => panic!("expected stale turn_a + resync, got {other:?}"),
        }
    }

    #[test]
    fn server_tool_error_and_duplicate_done_are_suppressed_without_ghost_open_call() {
        let mut parser = MiniCpmUnitParser::with_initial_kv(1000);
        let completed = Arc::new(Mutex::new(HashSet::new()));
        let turn = TurnContext {
            revision: 1,
            turn_id: 1,
        };

        parser.bind_unit_turn(Some(turn), Some(0));
        let _ = parser.handle_mid_unit_event(
            &json!({"type":"response.tool_call.begin","tool_call_id":"tc_err"}),
            false,
            &completed,
        );
        // Server emits done with error -> must clear call_origins, NOT add to completed_call_ids, NOT execute!
        let _ = parser.handle_mid_unit_event(
            &json!({
                "type": "response.tool_call.done",
                "tool_call_id": "tc_err",
                "error": "invalid_json",
                "full_text": "<function name=\"click\"><param name=\"x\">500</param><param name=\"y\">500</param></function>"
            }),
            false,
            &completed,
        );
        assert!(parser.call_origins.is_empty());
        assert!(!completed.lock().unwrap().contains("tc_err"));
        assert!(parser.completed_calls.is_empty());

        // Duplicate done for same call_id -> second one is ignored!
        let _ = parser.handle_mid_unit_event(
            &json!({
                "type": "response.tool_call.done",
                "tool_call_id": "tc_ok",
                "call": { "name": "wait", "arguments": { "ms": 500 } }
            }),
            false,
            &completed,
        );
        let _ = parser.handle_mid_unit_event(
            &json!({
                "type": "response.tool_call.done",
                "tool_call_id": "tc_ok",
                "call": { "name": "wait", "arguments": { "ms": 500 } }
            }),
            false,
            &completed,
        );
        assert_eq!(parser.completed_calls.len(), 1);
    }

    #[test]
    fn no_action_think_span_and_open_tool_continue_in_same_turn() {
        let mut parser = MiniCpmUnitParser::with_initial_kv(1000);
        let completed = Arc::new(Mutex::new(HashSet::new()));
        let turn = TurnContext {
            revision: 6,
            turn_id: 1,
        };

        // Unit 0: official `no_action` on non_spoken.end + `listen` on spoken.end -> continue in turn_id=1
        parser.bind_unit_turn(Some(turn), Some(0));
        let _ = parser.handle_mid_unit_event(
            &json!({"type":"response.spoken.end","reason":"listen"}),
            false,
            &completed,
        );
        let _ = parser.handle_mid_unit_event(
            &json!({"type":"response.non_spoken.end","reason":"no_action"}),
            false,
            &completed,
        );
        assert!(matches!(
            parser.finish_unit(false, 0),
            UnitCompletionAction::NeedContinuation { turn: t, .. } if t == turn
        ));

        // Unit 1: think.begin open -> continue in turn_id=1
        parser.bind_unit_turn(Some(turn), Some(1));
        let _ = parser.handle_mid_unit_event(&json!({"type":"response.think.begin"}), false, &completed);
        assert!(matches!(
            parser.finish_unit(false, 1),
            UnitCompletionAction::NeedContinuation { turn: t, .. } if t == turn
        ));

        // Unit 2: think.end + tool_call.begin + tool_call.done -> emits ToolCallsBatch in turn_id=1
        parser.bind_unit_turn(Some(turn), Some(2));
        let _ = parser.handle_mid_unit_event(&json!({"type":"response.think.end"}), false, &completed);
        let _ = parser.handle_mid_unit_event(
            &json!({"type":"response.tool_call.begin","tool_call_id":"tc_open_1"}),
            false,
            &completed,
        );
        let _ = parser.handle_mid_unit_event(
            &json!({
                "type": "response.tool_call.done",
                "tool_call_id": "tc_open_1",
                "call": { "name": "press_key", "arguments": { "keys": ["Win"] } }
            }),
            false,
            &completed,
        );
        let act2 = parser.finish_unit(false, 2);
        assert!(matches!(
            act2,
            UnitCompletionAction::EmitEvents { ref events, .. }
                if matches!(&events[0], SessionEvent::ToolCallsBatch { turn: Some(t), .. } if *t == turn)
        ));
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
    fn cancelled_multi_unit_and_kv_shrink_still_report_usage() {
        let mut parser = MiniCpmUnitParser::with_initial_kv(8000);
        let turn = TurnContext {
            revision: 4,
            turn_id: 1,
        };
        parser.bind_unit_turn(Some(turn), Some(0));
        let _ = parser.record_unit_metrics(&json!({"kv_cache_length": 4000, "vision_tokens": 64}));
        let act = parser.finish_unit(true, 0);
        assert_eq!(parser.last_kv_cache_len, 4000);
        match act {
            UnitCompletionAction::EmitEvents { events, .. } => {
                assert!(matches!(
                    &events[0],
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
    fn p1_01_stale_committed_and_delayed_metrics_never_prematurely_settle_new_unit() {
        let mut parser = MiniCpmUnitParser::with_initial_kv(1000);
        let turn = TurnContext {
            revision: 1,
            turn_id: 1,
        };

        // U10 starts and commits once
        parser.bind_unit_turn(Some(turn), Some(10));
        assert!(parser.can_settle_committed(Some(10)));
        let _ = parser.finish_unit(false, 0);
        // Duplicate U10 committed MUST be ignored
        assert!(!parser.can_settle_committed(Some(10)));

        // U11 starts (unsettled)
        parser.bind_unit_turn(Some(turn), Some(11));
        assert!(!parser.is_unit_settled());
        // Delayed U10 committed MUST NOT settle U11!
        assert!(!parser.can_settle_committed(Some(10)));
        assert!(!parser.is_unit_settled());

        // Delayed U10 metrics arrives while U11 is active -> returns Usage only, U11 stays unsettled!
        let u = parser.record_unit_metrics(&json!({
            "unit_index": 10,
            "kv_cache_length": 1200,
            "vision_tokens": 64
        }));
        assert!(u.is_some());
        assert!(!parser.is_unit_settled());
        // U11 committed succeeds cleanly
        assert!(parser.can_settle_committed(Some(11)));
    }

    #[test]
    fn p1_02_source_tags_never_promote_model_note_to_user_steer_and_preserve_planner_advice() {
        // Model's own spoken_note forwarded by runner MUST be [OBSERVATION], NEVER [USER_STEER]
        let note_from_model = format_post_tool_standalone_event(
            "你上一步的想法是：准备点击数字 6。以上是执行回执与最新画面。",
        );
        assert!(note_from_model.starts_with("[OBSERVATION]"));
        assert!(!note_from_model.contains("[USER_STEER]"));

        // Planner rescue advice appended AFTER generic "以上是上一步..." prefix MUST NOT be dropped!
        let with_planner = format_post_tool_standalone_event(
            "以上是上一步执行结果与最新画面。\n【规划顾问破局建议】诊断：连点空白处。建议：改用 type_text 输入 128*36 并回车。",
        );
        assert!(with_planner.starts_with("[PLANNER_ADVICE]"));
        assert!(with_planner.contains("128*36"));

        // Pure short boilerplate still produces concise [OBSERVATION] wake prompt
        let short = format_post_tool_standalone_event("以上是上一步执行结果与最新画面，请继续。");
        assert!(short.starts_with("[OBSERVATION]"));
        assert!(!short.contains("[USER_STEER]"));
    }

    #[test]
    fn p1_03_mixed_stale_unit_max_cont_skip_outputs_and_unparseable_done_never_drop_receipts() {
        let completed = Arc::new(Mutex::new(HashSet::new()));

        // Scenario A: mixed cross-Revision (rev 1) + current-Revision (rev 2) in same unit
        let mut p1 = MiniCpmUnitParser::with_initial_kv(1000);
        let t_old = TurnContext { revision: 1, turn_id: 1 };
        let t_new = TurnContext { revision: 2, turn_id: 2 };
        p1.bind_unit_turn(Some(t_old), Some(0));
        let _ = p1.handle_mid_unit_event(
            &json!({"type":"response.tool_call.begin","tool_call_id":"tc_old_rev"}),
            false,
            &completed,
        );
        let _ = p1.finish_unit(true, 0);

        p1.bind_unit_turn(Some(t_new), Some(1));
        let _ = p1.handle_mid_unit_event(
            &json!({
                "type":"response.tool_call.done",
                "tool_call_id":"tc_old_rev",
                "call":{"name":"click","arguments":{"x":100,"y":100}}
            }),
            false,
            &completed,
        );
        let _ = p1.handle_mid_unit_event(
            &json!({"type":"response.tool_call.begin","tool_call_id":"tc_cur_rev"}),
            false,
            &completed,
        );
        let _ = p1.handle_mid_unit_event(
            &json!({
                "type":"response.tool_call.done",
                "tool_call_id":"tc_cur_rev",
                "call":{"name":"wait","arguments":{"ms":500}}
            }),
            false,
            &completed,
        );
        match p1.finish_unit(false, 0) {
            UnitCompletionAction::EmitEvents { events, skip_outputs } => {
                assert!(matches!(
                    &events[0],
                    SessionEvent::ToolCallsBatch { turn: Some(t), .. } if *t == t_old
                ));
                assert!(skip_outputs.iter().any(|o| o.call_id == "tc_cur_rev"));
            }
            other => panic!("expected EmitEvents with tc_cur_rev cancelled receipt, got {other:?}"),
        }

        // Scenario B: pre-generated call completes right at MAX_CONTINUATION_UNITS -> skip_outputs preserved!
        let mut p2 = MiniCpmUnitParser::with_initial_kv(1000);
        let t3 = TurnContext { revision: 3, turn_id: 3 };
        let t4 = TurnContext { revision: 3, turn_id: 4 };
        p2.bind_unit_turn(Some(t3), Some(0));
        let _ = p2.handle_mid_unit_event(
            &json!({"type":"response.tool_call.begin","tool_call_id":"tc_pregen_12"}),
            false,
            &completed,
        );
        let _ = p2.finish_unit(false, 0);

        p2.bind_unit_turn(Some(t4), Some(12));
        let _ = p2.handle_mid_unit_event(
            &json!({
                "type":"response.tool_call.done",
                "tool_call_id":"tc_pregen_12",
                "call":{"name":"wait","arguments":{"ms":500}}
            }),
            false,
            &completed,
        );
        match p2.finish_unit(false, MAX_CONTINUATION_UNITS) {
            UnitCompletionAction::EmitEvents { skip_outputs, .. } => {
                assert_eq!(skip_outputs.len(), 1);
                assert_eq!(skip_outputs[0].call_id, "tc_pregen_12");
            }
            other => panic!("expected skip_outputs preserved at MAX_CONTINUATION_UNITS, got {other:?}"),
        }

        // Scenario C: non-error done with valid call_id but unparseable structure -> emits MalformedAction!
        let mut p3 = MiniCpmUnitParser::with_initial_kv(1000);
        p3.bind_unit_turn(Some(t4), Some(13));
        let _ = p3.handle_mid_unit_event(
            &json!({
                "type":"response.tool_call.done",
                "tool_call_id":"tc_bad_shape",
                "full_text":"totally broken non-xml"
            }),
            false,
            &completed,
        );
        match p3.finish_unit(false, 0) {
            UnitCompletionAction::EmitEvents { events, .. } => {
                assert!(matches!(
                    &events[0],
                    SessionEvent::MalformedAction { call_id, .. } if call_id == "tc_bad_shape"
                ));
            }
            other => panic!("expected MalformedAction for unparseable non-error done, got {other:?}"),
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
