use async_trait::async_trait;
use base64::engine::general_purpose::STANDARD as BASE64;
use base64::Engine;
use futures_util::{SinkExt, StreamExt};
use serde_json::{json, Value};
use std::collections::{HashSet, VecDeque};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::sync::{mpsc, Notify};
use tokio::task::JoinHandle;
use tokio_tungstenite::tungstenite::client::IntoClientRequest;
use tokio_tungstenite::tungstenite::http::HeaderValue;
use tokio_tungstenite::tungstenite::Message;

use crate::config::ProviderProfile;
use crate::model::session::{ModelSession, ToolResultPayload};
use crate::model::tools::{parse_action_from_tool_call, realtime_tool_definitions};
use crate::model::{ProposedToolCall, SessionEvent, TokenUsage, TurnContext};

/// Qwen-Omni-Realtime WebSocket server enforces max single frame length = 262144 bytes
/// and officially recommends raw JPEG <= 190KB.
const MAX_JPEG_RAW_BYTES: usize = 180_000;
const MAX_WS_TEXT_FRAME_BYTES: usize = 260_000;

enum OutboundCmd {
    /// A complete next-turn trigger (commit visual frame + response.create) with optional tool outputs first.
    StartTurn {
        tool_outputs: Vec<ToolResultPayload>,
        visual_b64: Option<String>,
        next_note: String,
        turn: TurnContext,
    },
    /// Only deliver pending tool outputs (no commit, no response.create).
    DeliverOutputsOnly(Vec<ToolResultPayload>),
    Cancel,
    SessionUpdate(Value),
    Close,
}

/// Preserves any `tool_outputs` carried by a superseded or cancelled `StartTurn` into `pre_outputs`,
/// deduplicating by `call_id` (keeping the earliest/actual execution output).
fn preserve_turn_outputs(
    superseded: Option<OutboundCmd>,
    pre_outputs: &mut Vec<ToolResultPayload>,
) {
    if let Some(OutboundCmd::StartTurn { tool_outputs, .. }) = superseded {
        append_dedup_outputs(pre_outputs, tool_outputs);
    }
}

fn append_dedup_outputs(target: &mut Vec<ToolResultPayload>, incoming: Vec<ToolResultPayload>) {
    for item in incoming {
        if !target.iter().any(|existing| existing.call_id == item.call_id) {
            target.push(item);
        }
    }
}

pub fn qwen_tool_definitions() -> Value {
    let mut arr = realtime_tool_definitions();
    for item in arr.as_array_mut().expect("array").iter_mut() {
        let name = item.get("name").cloned().unwrap_or(Value::Null);
        let description = item.get("description").cloned().unwrap_or(Value::Null);
        let parameters = item.get("parameters").cloned().unwrap_or(Value::Null);
        *item = json!({
            "type": "function",
            "function": {
                "name": name,
                "description": description,
                "parameters": parameters
            }
        });
    }
    arr
}

/// Strictly guarantees the returned JPEG is `<= MAX_JPEG_RAW_BYTES` (180KB),
/// shrinking both dimensions and quality as needed (P1-10). Never returns oversized raw bytes.
pub fn ensure_jpeg_within_limit(jpeg_bytes: &[u8]) -> Result<Vec<u8>, String> {
    if jpeg_bytes.len() <= MAX_JPEG_RAW_BYTES {
        return Ok(jpeg_bytes.to_vec());
    }
    let img = image::load_from_memory_with_format(jpeg_bytes, image::ImageFormat::Jpeg)
        .map_err(|e| format!("无法解码超限 JPEG 进行二次压缩: {e}"))?;
    let mut max_dim = 1024u32;
    let mut quality = 68u8;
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
            if out.len() <= MAX_JPEG_RAW_BYTES {
                return Ok(out);
            }
        }
        if quality > 24 {
            quality = quality.saturating_sub(12).max(20);
        } else if max_dim > 256 {
            max_dim = ((max_dim * 3) / 4).max(256);
            quality = 56;
        } else {
            break;
        }
    }
    Err(format!(
        "图片压缩后仍超过 {} 字节协议上限",
        MAX_JPEG_RAW_BYTES
    ))
}

fn decode_and_cap_b64(b64: &str) -> Result<String, String> {
    let bytes = BASE64
        .decode(b64)
        .map_err(|e| format!("图片 Base64 非法: {e}"))?;
    let capped = ensure_jpeg_within_limit(&bytes)?;
    Ok(BASE64.encode(capped))
}

/// 400ms of 16kHz mono PCM16 silence (6400 samples * 2 = 12800 bytes).
/// Minimum commit duration on DashScope is >100ms; 400ms is safely above threshold and costs ~28 tokens.
fn silence_audio_b64() -> &'static str {
    static ONCE: std::sync::OnceLock<String> = std::sync::OnceLock::new();
    ONCE.get_or_init(|| BASE64.encode(vec![0u8; 12_800])).as_str()
}

pub fn build_manual_turn_commit_events(image_b64: &str) -> Result<Vec<String>, String> {
    let capped_b64 = decode_and_cap_b64(image_b64)?;
    let img_ev = json!({ "type": "input_image_buffer.append", "image": capped_b64 }).to_string();
    if img_ev.len() > MAX_WS_TEXT_FRAME_BYTES {
        return Err(format!(
            "单帧图片事件长度 {} 超过 WebSocket 帧上限 {}",
            img_ev.len(),
            MAX_WS_TEXT_FRAME_BYTES
        ));
    }
    Ok(vec![
        json!({ "type": "input_audio_buffer.append", "audio": silence_audio_b64() }).to_string(),
        img_ev,
        json!({ "type": "input_audio_buffer.commit" }).to_string(),
    ])
}

/// Strictly turn-serialized Qwen-Omni Realtime adapter (Manual turn mode).
/// - Never sends `response.create` while a response is active on the server.
/// - Preserves tool outputs even when a queued turn is superseded/cancelled.
/// - Binds every `response.create` to an immutable `TurnContext` propagated onto emitted events.
/// - Cleanly aborts reader/writer tasks on close or drop.
pub struct QwenRealtimeSession {
    cmd_tx: mpsc::UnboundedSender<OutboundCmd>,
    latest_cached_frame: Arc<Mutex<Option<String>>>,
    privacy_shield_slot: Arc<Mutex<Option<Arc<AtomicBool>>>>,
    closed: Arc<AtomicBool>,
    close_notify: Arc<Notify>,
    writer_handle: Mutex<Option<JoinHandle<()>>>,
    reader_handle: Mutex<Option<JoinHandle<()>>>,
}

impl Drop for QwenRealtimeSession {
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

impl QwenRealtimeSession {
    pub async fn connect(
        provider: &ProviderProfile,
        model: &str,
        system_prompt: String,
    ) -> Result<(Self, mpsc::UnboundedReceiver<SessionEvent>), String> {
        let ws_host = provider.ws_host.trim();
        if ws_host.is_empty() {
            return Err(format!("服务商 {} 缺少 Realtime WebSocket 地址", provider.name));
        }
        let api_key = provider.api_key.trim();
        if api_key.is_empty() {
            return Err(format!("请先填写 {} 的 API Key", provider.name));
        }

        let ws_url = if ws_host.contains('?') {
            format!("{ws_host}&model={model}")
        } else {
            format!("{ws_host}?model={model}")
        };

        let mut req = ws_url
            .as_str()
            .into_client_request()
            .map_err(|e| format!("构造 WebSocket 请求失败: {e}"))?;
        req.headers_mut().insert(
            "Authorization",
            HeaderValue::from_str(&format!("Bearer {api_key}"))
                .map_err(|e| format!("API Key Header 非法: {e}"))?,
        );

        if provider.id == "openai" {
            req.headers_mut()
                .insert("OpenAI-Beta", HeaderValue::from_static("realtime=v1"));
        }
        if !provider.workspace_id.trim().is_empty() {
            if let Ok(ws_id) = HeaderValue::from_str(provider.workspace_id.trim()) {
                req.headers_mut().insert("X-DashScope-WorkSpace", ws_id);
            }
        }

        let (ws_stream, _resp) = tokio::time::timeout(
            Duration::from_secs(10),
            tokio_tungstenite::connect_async(req),
        )
        .await
        .map_err(|_| "连接 Qwen-Omni Realtime 超时 (10s)".to_string())?
        .map_err(|e| format!("WebSocket 握手失败: {e}"))?;

        let (mut ws_sink, mut ws_source) = ws_stream.split();

        // 1. Wait for session.created
        let mut got_created = false;
        for _ in 0..4 {
            if let Ok(Some(Ok(Message::Text(txt)))) =
                tokio::time::timeout(Duration::from_secs(5), ws_source.next()).await
            {
                if let Ok(v) = serde_json::from_str::<Value>(&txt) {
                    match v.get("type").and_then(|x| x.as_str()).unwrap_or("") {
                        "error" => return Err(format!("服务端建连失败: {}", extract_error_message(&v))),
                        "session.created" => {
                            got_created = true;
                            break;
                        }
                        _ => {}
                    }
                }
            } else {
                break;
            }
        }
        if !got_created {
            tracing::warn!("未显式读到 session.created，继续发送 session.update");
        }

        // 2. Send session.update and wait for session.updated
        let session_update = json!({
            "type": "session.update",
            "session": {
                "modalities": ["text"],
                "instructions": system_prompt,
                "turn_detection": Value::Null,
                // Pure-text desktop mode uses silent audio anchors only — disable server ASR
                // to avoid wasting server transcription turns and turn-queue slots.
                "input_audio_transcription": Value::Null,
                "tools": qwen_tool_definitions(),
                "tool_choice": "auto",
                "max_tokens": 4096
            }
        });
        ws_sink
            .send(Message::Text(session_update.to_string().into()))
            .await
            .map_err(|e| format!("发送 session.update 失败: {e}"))?;

        let updated_deadline = tokio::time::Instant::now() + Duration::from_secs(10);
        let mut confirmed = false;
        while tokio::time::Instant::now() < updated_deadline {
            let remain = updated_deadline.saturating_duration_since(tokio::time::Instant::now());
            match tokio::time::timeout(remain, ws_source.next()).await {
                Ok(Some(Ok(Message::Text(txt)))) => {
                    if let Ok(v) = serde_json::from_str::<Value>(&txt) {
                        match v.get("type").and_then(|x| x.as_str()).unwrap_or("") {
                            "session.updated" => {
                                confirmed = true;
                                break;
                            }
                            "error" => {
                                return Err(format!(
                                    "session.update 参数被服务端拒绝: {}",
                                    extract_error_message(&v)
                                ));
                            }
                            _ => {}
                        }
                    }
                }
                _ => break,
            }
        }
        if !confirmed {
            return Err("等待服务端 session.updated 确认超时".to_string());
        }

        let (event_tx, event_rx) = mpsc::unbounded_channel::<SessionEvent>();
        let (cmd_tx, mut cmd_rx) = mpsc::unbounded_channel::<OutboundCmd>();
        let latest_cached_frame: Arc<Mutex<Option<String>>> = Arc::new(Mutex::new(None));
        let privacy_shield_slot: Arc<Mutex<Option<Arc<AtomicBool>>>> = Arc::new(Mutex::new(None));
        let closed = Arc::new(AtomicBool::new(false));
        let close_notify = Arc::new(Notify::new());

        // Shared turn-serialization & TurnContext binding between writer and reader tasks
        let response_active = Arc::new(AtomicBool::new(false));
        let server_response_started = Arc::new(AtomicBool::new(false));
        let response_state_notify = Arc::new(Notify::new());
        let sent_turns: Arc<Mutex<VecDeque<TurnContext>>> = Arc::new(Mutex::new(VecDeque::new()));

        // Writer task: enforces strict single-response-at-a-time ordering and preserves all tool outputs
        let w_closed = closed.clone();
        let w_err_tx = event_tx.clone();
        let w_resp_active = response_active.clone();
        let w_srv_started = server_response_started.clone();
        let w_notify = response_state_notify.clone();
        let w_sent_turns = sent_turns.clone();
        let w_priv_slot = privacy_shield_slot.clone();
        let writer_handle = tokio::spawn(async move {
            let mut pending_turn: Option<OutboundCmd> = None;
            let mut pending_pre_outputs: Vec<ToolResultPayload> = Vec::new();
            let mut cancel_deadline: Option<tokio::time::Instant> = None;
            let mut cancel_requested: bool = false;
            let mut cancel_sent: bool = false;

            async fn send_raw<S>(sink: &mut S, text: String) -> Result<(), String>
            where
                S: futures_util::Sink<Message> + Unpin,
                S::Error: std::fmt::Display,
            {
                if text.len() > MAX_WS_TEXT_FRAME_BYTES {
                    return Err(format!(
                        "消息长度 {} 超过 WebSocket 上限 {}",
                        text.len(),
                        MAX_WS_TEXT_FRAME_BYTES
                    ));
                }
                tokio::time::timeout(Duration::from_secs(5), sink.send(Message::Text(text.into())))
                    .await
                    .map_err(|_| "WebSocket 底层发送超时 (5s)".to_string())?
                    .map_err(|e| format!("{e}"))
            }

            let is_privacy_shielded = || -> bool {
                w_priv_slot
                    .lock()
                    .ok()
                    .and_then(|g| g.as_ref().map(|f| f.load(Ordering::Acquire)))
                    .unwrap_or(false)
            };

            loop {
                let is_active = w_resp_active.load(Ordering::Acquire);
                let is_srv_started = w_srv_started.load(Ordering::Acquire);

                // Reset cancel flags once the active response has terminated
                if !is_active {
                    cancel_requested = false;
                    cancel_sent = false;
                    cancel_deadline = None;
                }

                // If cancel was requested before `response.created`, send `response.cancel` as soon as server starts
                if is_active && is_srv_started && cancel_requested && !cancel_sent {
                    if send_raw(&mut ws_sink, json!({"type":"response.cancel"}).to_string())
                        .await
                        .is_err()
                    {
                        w_resp_active.store(false, Ordering::Release);
                        if !w_closed.load(Ordering::Acquire) {
                            let _ = w_err_tx.send(SessionEvent::StreamClosed(
                                "发送 response.cancel 失败".to_string(),
                            ));
                        }
                        break;
                    }
                    cancel_sent = true;
                    cancel_deadline = Some(tokio::time::Instant::now() + Duration::from_millis(1200));
                }

                // If cancel deadline expired while response is STILL stuck active -> report desync so runner rebuilds
                if is_active
                    && cancel_deadline
                        .map(|d| tokio::time::Instant::now() >= d)
                        .unwrap_or(false)
                {
                    cancel_requested = false;
                    cancel_sent = false;
                    cancel_deadline = None;
                    if !w_closed.load(Ordering::Acquire) {
                        let _ = w_err_tx.send(SessionEvent::RecoverableError(
                            "response.cancel 超时，服务端活跃回合未结束（触发会话同步重建）".to_string(),
                        ));
                    }
                }

                // Flush queued StartTurn only when no response is active on server
                if pending_turn.is_some() && !w_resp_active.load(Ordering::Acquire) {
                    if let Some(turn) = pending_turn.take() {
                        cancel_requested = false;
                        cancel_sent = false;
                        cancel_deadline = None;
                        let (tool_outputs, visual_b64, next_note, turn_ctx) = match turn {
                            OutboundCmd::StartTurn {
                                tool_outputs,
                                visual_b64,
                                next_note,
                                turn,
                            } => (tool_outputs, visual_b64, next_note, turn),
                            _ => continue,
                        };
                        // P0-03: last-millisecond wire gate — NEVER send queued visual frame if privacy shield is ON!
                        if is_privacy_shielded() {
                            append_dedup_outputs(&mut pending_pre_outputs, tool_outputs);
                            tracing::info!(target: "qwen_wire", "隐私遮蔽已开启，Writer 拦截并丢弃在途视觉回合");
                            continue;
                        }
                        let mut all_outputs = std::mem::take(&mut pending_pre_outputs);
                        append_dedup_outputs(&mut all_outputs, tool_outputs);
                        tracing::debug!(
                            target: "qwen_wire",
                            "FLUSH StartTurn: {} tool_outputs, has_visual={}, rev={}, turn_id={}",
                            all_outputs.len(),
                            visual_b64.is_some(),
                            turn_ctx.revision,
                            turn_ctx.turn_id
                        );
                        let mut send_ok = true;
                        for tr in all_outputs {
                            let payload = json!({
                                "type": "conversation.item.create",
                                "item": {
                                    "type": "function_call_output",
                                    "call_id": tr.call_id,
                                    "output": tr.receipt_json
                                }
                            });
                            if send_raw(&mut ws_sink, payload.to_string()).await.is_err() {
                                send_ok = false;
                                break;
                            }
                        }
                        let mut aborted_for_privacy = false;
                        if send_ok {
                            if let Some(vb64) = visual_b64 {
                                // P0-02: re-check privacy shield right AFTER tool_outputs awaits, BEFORE image upload
                                if is_privacy_shielded() {
                                    tracing::info!(target: "qwen_wire", "回执发送后检测到隐私遮蔽开启，取消图片提交与回合");
                                    aborted_for_privacy = true;
                                } else {
                                    match build_manual_turn_commit_events(&vb64) {
                                        Ok(events) => {
                                            let mut sent_any_buffer = false;
                                            for ev in events {
                                                if is_privacy_shielded() {
                                                    aborted_for_privacy = true;
                                                    if sent_any_buffer {
                                                        // Partial buffer already appended -> close session so no stale buffer leaks
                                                        tracing::info!(target: "qwen_wire", "缓冲上传中途触发隐私遮蔽，主动关闭连接清除残留缓冲");
                                                        if !w_closed.load(Ordering::Acquire) {
                                                            let _ = w_err_tx.send(SessionEvent::StreamClosed(
                                                                "隐私遮蔽开启，终止在途缓冲上传".to_string(),
                                                            ));
                                                        }
                                                        send_ok = false;
                                                    }
                                                    break;
                                                }
                                                if send_raw(&mut ws_sink, ev).await.is_err() {
                                                    send_ok = false;
                                                    break;
                                                }
                                                sent_any_buffer = true;
                                            }
                                        }
                                        Err(e) => {
                                            tracing::warn!(target: "qwen_wire", "跳过发送超限帧: {e}");
                                            send_ok = false;
                                        }
                                    }
                                }
                            }
                        }
                        if aborted_for_privacy {
                            w_resp_active.store(false, Ordering::Release);
                            if !send_ok {
                                break;
                            }
                            continue;
                        }
                        if send_ok && is_privacy_shielded() {
                            w_resp_active.store(false, Ordering::Release);
                            tracing::info!(target: "qwen_wire", "response.create 前检测到隐私遮蔽开启，主动关闭连接避免残留提交");
                            if !w_closed.load(Ordering::Acquire) {
                                let _ = w_err_tx.send(SessionEvent::StreamClosed(
                                    "隐私遮蔽开启，终止响应创建".to_string(),
                                ));
                            }
                            break;
                        }
                        if send_ok {
                            let resp = json!({
                                "type": "response.create",
                                "response": {
                                    "modalities": ["text"],
                                    "instructions": next_note
                                }
                            });
                            if let Ok(mut q) = w_sent_turns.lock() {
                                q.push_back(turn_ctx);
                            }
                            w_resp_active.store(true, Ordering::Release);
                            if send_raw(&mut ws_sink, resp.to_string()).await.is_err() {
                                w_resp_active.store(false, Ordering::Release);
                                if let Ok(mut q) = w_sent_turns.lock() {
                                    let _ = q.pop_back();
                                }
                                let _ = w_err_tx.send(SessionEvent::StreamClosed(
                                    "发送 response.create 失败".to_string(),
                                ));
                                break;
                            }
                        } else {
                            w_resp_active.store(false, Ordering::Release);
                            if !w_closed.load(Ordering::Acquire) {
                                let _ = w_err_tx.send(SessionEvent::StreamClosed(
                                    "发送工具结果/帧失败".to_string(),
                                ));
                            }
                            break;
                        }
                        continue;
                    }
                }

                // Flush standalone pre-outputs whenever idle with no pending turn (P1-03: report error & break)
                if pending_turn.is_none()
                    && !pending_pre_outputs.is_empty()
                    && !w_resp_active.load(Ordering::Acquire)
                {
                    let to_send = std::mem::take(&mut pending_pre_outputs);
                    let mut out_ok = true;
                    for tr in to_send {
                        let payload = json!({
                            "type": "conversation.item.create",
                            "item": {
                                "type": "function_call_output",
                                "call_id": tr.call_id,
                                "output": tr.receipt_json
                            }
                        });
                        if send_raw(&mut ws_sink, payload.to_string()).await.is_err() {
                            out_ok = false;
                            break;
                        }
                    }
                    if !out_ok {
                        if !w_closed.load(Ordering::Acquire) {
                            let _ = w_err_tx.send(SessionEvent::StreamClosed(
                                "补发工具回执写入失败".to_string(),
                            ));
                        }
                        break;
                    }
                    continue;
                }

                tokio::select! {
                    biased;
                    cmd = cmd_rx.recv() => {
                        match cmd {
                            Some(OutboundCmd::StartTurn { .. }) => {
                                preserve_turn_outputs(pending_turn.take(), &mut pending_pre_outputs);
                                pending_turn = cmd;
                                if w_resp_active.load(Ordering::Acquire) {
                                    cancel_requested = true;
                                    if w_srv_started.load(Ordering::Acquire) && !cancel_sent {
                                        if send_raw(&mut ws_sink, json!({"type":"response.cancel"}).to_string()).await.is_err() {
                                            if !w_closed.load(Ordering::Acquire) {
                                                let _ = w_err_tx.send(SessionEvent::StreamClosed("发送 response.cancel 失败".to_string()));
                                            }
                                            break;
                                        }
                                        cancel_sent = true;
                                        cancel_deadline = Some(tokio::time::Instant::now() + Duration::from_millis(1200));
                                    } else if cancel_deadline.is_none() {
                                        cancel_deadline = Some(tokio::time::Instant::now() + Duration::from_millis(2500));
                                    }
                                }
                                continue;
                            }
                            Some(OutboundCmd::DeliverOutputsOnly(outputs)) => {
                                if w_resp_active.load(Ordering::Acquire) || pending_turn.is_some() {
                                    append_dedup_outputs(&mut pending_pre_outputs, outputs);
                                    continue;
                                }
                                let mut out_ok = true;
                                for tr in outputs {
                                    let payload = json!({
                                        "type": "conversation.item.create",
                                        "item": { "type": "function_call_output", "call_id": tr.call_id, "output": tr.receipt_json }
                                    });
                                    if send_raw(&mut ws_sink, payload.to_string()).await.is_err() {
                                        out_ok = false;
                                        break;
                                    }
                                }
                                if !out_ok {
                                    if !w_closed.load(Ordering::Acquire) {
                                        let _ = w_err_tx.send(SessionEvent::StreamClosed("纯工具回执发送失败".to_string()));
                                    }
                                    break;
                                }
                            }
                            Some(OutboundCmd::Cancel) => {
                                preserve_turn_outputs(pending_turn.take(), &mut pending_pre_outputs);
                                if w_resp_active.load(Ordering::Acquire) {
                                    cancel_requested = true;
                                    if w_srv_started.load(Ordering::Acquire) && !cancel_sent {
                                        if send_raw(&mut ws_sink, json!({"type":"response.cancel"}).to_string()).await.is_err() {
                                            if !w_closed.load(Ordering::Acquire) {
                                                let _ = w_err_tx.send(SessionEvent::StreamClosed("发送 response.cancel 失败".to_string()));
                                            }
                                            break;
                                        }
                                        cancel_sent = true;
                                        cancel_deadline = Some(tokio::time::Instant::now() + Duration::from_millis(1200));
                                    } else if cancel_deadline.is_none() {
                                        cancel_deadline = Some(tokio::time::Instant::now() + Duration::from_millis(2500));
                                    }
                                }
                            }
                            Some(OutboundCmd::SessionUpdate(val)) => {
                                if send_raw(&mut ws_sink, val.to_string()).await.is_err() {
                                    if !w_closed.load(Ordering::Acquire) {
                                        let _ = w_err_tx.send(SessionEvent::StreamClosed("发送 session.update 失败".to_string()));
                                    }
                                    break;
                                }
                            }
                            Some(OutboundCmd::Close) | None => {
                                let _ = tokio::time::timeout(Duration::from_millis(120), ws_sink.close()).await;
                                break;
                            }
                        }
                    }
                    _ = w_notify.notified() => {
                        continue;
                    }
                    _ = tokio::time::sleep(Duration::from_millis(80)) => {
                        continue;
                    }
                }
            }
            w_closed.store(true, Ordering::Release);
        });

        // Reader task: wakes immediately on close_notify and strictly binds Option<TurnContext> (P0-04)
        let r_closed = closed.clone();
        let r_close_notify = close_notify.clone();
        let r_resp_active = response_active.clone();
        let r_srv_started = server_response_started.clone();
        let r_notify = response_state_notify.clone();
        let r_sent_turns = sent_turns.clone();
        let reader_handle = tokio::spawn(async move {
            let mut parser = QwenEventParser::default();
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
                        if let Ok(val) = serde_json::from_str::<Value>(&txt) {
                            let t = val.get("type").and_then(|x| x.as_str()).unwrap_or("");
                            if t == "response.created" {
                                r_resp_active.store(true, Ordering::Release);
                                r_srv_started.store(true, Ordering::Release);
                                let bound_turn = r_sent_turns
                                    .lock()
                                    .ok()
                                    .and_then(|mut q| q.pop_front());
                                let resp_id = val
                                    .get("response")
                                    .and_then(|r| r.get("id"))
                                    .and_then(|i| i.as_str())
                                    .map(|s| s.to_string());
                                parser.bind_response(bound_turn, resp_id);
                                r_notify.notify_one();
                            }
                            if t == "response.done" {
                                r_resp_active.store(false, Ordering::Release);
                                r_srv_started.store(false, Ordering::Release);
                                r_notify.notify_one();
                            }
                            match t {
                                "response.created" | "response.done" | "response.function_call_arguments.done" | "error" => {
                                    let extra = if t == "response.done" {
                                        val.get("response").and_then(|r| r.get("status")).and_then(|s| s.as_str()).unwrap_or("")
                                    } else if t == "response.function_call_arguments.done" {
                                        val.get("name").and_then(|s| s.as_str()).unwrap_or("")
                                    } else { "" };
                                    tracing::debug!(target: "qwen_wire", "RECV {} ({}) id={}", t, extra, val.get("event_id").and_then(|e| e.as_str()).unwrap_or(""));
                                }
                                _ => {}
                            }
                            if let Some(ev_list) = parser.handle_server_event(&val) {
                                for ev in ev_list {
                                    if matches!(&ev, SessionEvent::ContentFiltered { .. }) {
                                        r_resp_active.store(false, Ordering::Release);
                                        r_srv_started.store(false, Ordering::Release);
                                        r_notify.notify_one();
                                    }
                                    if event_tx.send(ev).is_err() {
                                        return;
                                    }
                                }
                            }
                        }
                    }
                    Ok(Message::Close(frame)) => {
                        r_resp_active.store(false, Ordering::Release);
                        r_srv_started.store(false, Ordering::Release);
                        r_notify.notify_one();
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
                        r_resp_active.store(false, Ordering::Release);
                        r_srv_started.store(false, Ordering::Release);
                        r_notify.notify_one();
                        if !r_closed.load(Ordering::Acquire) {
                            let _ = event_tx.send(SessionEvent::StreamClosed(format!("WebSocket 读取异常: {e}")));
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
impl ModelSession for QwenRealtimeSession {
    fn protocol_id(&self) -> &'static str {
        "qwen-omni-realtime-ws"
    }

    async fn push_frame(&self, frame_jpeg_b64: String, _is_keyframe: bool) -> Result<(), String> {
        if self.closed.load(Ordering::Acquire) {
            return Err("WebSocket 会话已关闭".to_string());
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
            return Err("WebSocket 会话已关闭".to_string());
        }
        if trigger_response {
            let frame_b64 = self.latest_frame_or_err()?;
            self.cmd_tx
                .send(OutboundCmd::StartTurn {
                    tool_outputs: Vec::new(),
                    visual_b64: Some(frame_b64),
                    next_note: text,
                    turn,
                })
                .map_err(|_| "发送任务回合失败：通道已关闭".to_string())?;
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
            return Err("WebSocket 会话已关闭".to_string());
        }
        let visual = roi_image_b64.unwrap_or(visual_frame_b64);
        self.cmd_tx
            .send(OutboundCmd::StartTurn {
                tool_outputs: results,
                visual_b64: Some(visual),
                next_note: if next_turn_note.is_empty() {
                    "以上是上一步执行结果与最新画面，请继续调用工具推进任务。".to_string()
                } else {
                    next_turn_note
                },
                turn,
            })
            .map_err(|_| "回传工具结果失败：通道已关闭".to_string())?;
        Ok(())
    }

    async fn deliver_tool_outputs_only(&self, results: Vec<ToolResultPayload>) -> Result<(), String> {
        if results.is_empty() {
            return Ok(());
        }
        if self.closed.load(Ordering::Acquire) {
            return Err("WebSocket 会话已关闭，无法发送工具回执".to_string());
        }
        self.cmd_tx
            .send(OutboundCmd::DeliverOutputsOnly(results))
            .map_err(|_| "发送纯工具回执失败：通道已关闭".to_string())?;
        Ok(())
    }

    async fn interrupt(&self) -> Result<(), String> {
        if self.closed.load(Ordering::Acquire) {
            return Ok(());
        }
        let _ = self.cmd_tx.send(OutboundCmd::Cancel);
        Ok(())
    }

    async fn set_transcription_enabled(&self, enabled: bool) -> Result<(), String> {
        if self.closed.load(Ordering::Acquire) {
            return Err("WebSocket 会话已关闭".to_string());
        }
        let value = if enabled {
            json!({ "model": "qwen3-asr-flash-realtime" })
        } else {
            Value::Null
        };
        let update = json!({
            "type": "session.update",
            "session": { "input_audio_transcription": value }
        });
        self.cmd_tx
            .send(OutboundCmd::SessionUpdate(update))
            .map_err(|_| "更新音频转录配置失败：通道已关闭".to_string())?;
        Ok(())
    }

    async fn close(&self) -> Result<(), String> {
        self.closed.store(true, Ordering::Release);
        let _ = self.cmd_tx.send(OutboundCmd::Close);
        self.close_notify.notify_waiters();
        let wh = self.writer_handle.lock().ok().and_then(|mut g| g.take());
        let rh = self.reader_handle.lock().ok().and_then(|mut g| g.take());
        if let Some(mut h) = wh {
            if tokio::time::timeout(Duration::from_millis(150), &mut h)
                .await
                .is_err()
            {
                h.abort();
            }
        }
        if let Some(mut h) = rh {
            if tokio::time::timeout(Duration::from_millis(150), &mut h)
                .await
                .is_err()
            {
                h.abort();
            }
        }
        Ok(())
    }
}

fn is_content_filter_signal(code: &str, message: &str) -> bool {
    let c = code.to_ascii_lowercase();
    let m = message.to_ascii_lowercase();
    c.contains("data_inspection")
        || c.contains("content_filter")
        || c.contains("inappropriate")
        || c.contains("moderation")
        || m.contains("data_inspection")
        || m.contains("inappropriate content")
        || m.contains("content filter")
        || m.contains("敏感信息")
        || m.contains("内容安全")
}

fn is_benign_protocol_error(code: &str, message: &str) -> bool {
    let c = code.to_ascii_lowercase();
    let m = message.to_ascii_lowercase();
    let cancel_related = c.contains("cancel") || m.contains("cancel");
    if cancel_related
        && (m.contains("no active")
            || m.contains("not active")
            || m.contains("nothing to cancel")
            || m.contains("already")
            || c.contains("response_cancel"))
    {
        return true;
    }
    if m.contains("no active response") || m.contains("cannot cancel response before") {
        return true;
    }
    false
}

fn extract_error_message(val: &Value) -> String {
    let err = val.get("error").unwrap_or(val);
    let code = err.get("code").and_then(|c| c.as_str()).unwrap_or("");
    let msg = err
        .get("message")
        .and_then(|m| m.as_str())
        .unwrap_or("未知服务端错误");
    if code.is_empty() {
        msg.to_string()
    } else {
        format!("[{code}] {msg}")
    }
}

pub struct QwenEventParser {
    text_buf: String,
    collected_calls: Vec<(String, String, String)>,
    seen_call_ids: HashSet<String>,
    active_turn: Option<TurnContext>,
    expected_response_id: Option<String>,
}

impl Default for QwenEventParser {
    fn default() -> Self {
        Self {
            text_buf: String::new(),
            collected_calls: Vec::new(),
            seen_call_ids: HashSet::new(),
            active_turn: None,
            expected_response_id: None,
        }
    }
}

impl QwenEventParser {
    pub fn bind_response(&mut self, turn: Option<TurnContext>, response_id: Option<String>) {
        self.active_turn = turn;
        self.expected_response_id = response_id;
    }

    pub fn set_active_turn(&mut self, turn: TurnContext) {
        self.active_turn = Some(turn);
    }

    pub fn handle_server_event(&mut self, val: &Value) -> Option<Vec<SessionEvent>> {
        let mut out = Vec::new();
        let ev_type = val.get("type").and_then(|t| t.as_str()).unwrap_or("");

        match ev_type {
            "response.created" => {
                self.text_buf.clear();
                self.collected_calls.clear();
            }
            "response.text.delta" => {
                if let Some(delta) = val.get("delta").and_then(|d| d.as_str()) {
                    self.text_buf.push_str(delta);
                    let preview = self.text_buf.trim();
                    if !preview.is_empty() {
                        out.push(SessionEvent::Subtitle(preview.chars().take(120).collect()));
                    }
                }
            }
            "response.function_call_arguments.done" => {
                let call_id = val.get("call_id").and_then(|c| c.as_str()).unwrap_or("").to_string();
                let name = val.get("name").and_then(|n| n.as_str()).unwrap_or("").to_string();
                let args = val.get("arguments").and_then(|a| a.as_str()).unwrap_or("{}").to_string();
                if !call_id.is_empty() && self.seen_call_ids.insert(call_id.clone()) {
                    self.collected_calls.push((call_id, name, args));
                }
            }
            "response.output_item.done" => {
                if let Some(item) = val.get("item") {
                    if item.get("type").and_then(|t| t.as_str()) == Some("function_call") {
                        let call_id = item.get("call_id").and_then(|c| c.as_str()).unwrap_or("").to_string();
                        let name = item.get("name").and_then(|n| n.as_str()).unwrap_or("").to_string();
                        let args = item.get("arguments").and_then(|a| a.as_str()).unwrap_or("{}").to_string();
                        if !call_id.is_empty() && self.seen_call_ids.insert(call_id.clone()) {
                            self.collected_calls.push((call_id, name, args));
                        }
                    }
                }
            }
            "response.done" => {
                // Consume turn binding on terminal response.done so subsequent unbound responses cannot reuse it (P0-04)
                let mut turn_for_done = self.active_turn.take();
                let expected_resp_id = self.expected_response_id.take();

                if let Some(resp) = val.get("response") {
                    if let (Some(exp_id), Some(got_id)) = (
                        expected_resp_id.as_deref(),
                        resp.get("id").and_then(|x| x.as_str()),
                    ) {
                        if exp_id != got_id {
                            tracing::warn!(
                                expected = %exp_id,
                                got = %got_id,
                                "response.done 的 response.id 与 response.created 不匹配，撤销回合绑定"
                            );
                            turn_for_done = None;
                        }
                    }

                    let parsed_usage = resp.get("usage").and_then(|usage| {
                        let input_tokens = usage.get("input_tokens").and_then(|n| n.as_u64()).unwrap_or(0);
                        let output_tokens = usage.get("output_tokens").and_then(|n| n.as_u64()).unwrap_or(0);
                        if input_tokens > 0 || output_tokens > 0 {
                            Some(TokenUsage {
                                input_tokens,
                                output_tokens,
                            })
                        } else {
                            None
                        }
                    });

                    let status = resp.get("status").and_then(|s| s.as_str()).unwrap_or("");
                    if status == "failed" || status == "incomplete" {
                        if let Some(u) = parsed_usage {
                            out.push(SessionEvent::Usage(u));
                        }
                        self.collected_calls.clear();
                        let details = resp.get("status_details");
                        let err_obj = details.and_then(|d| d.get("error")).unwrap_or(resp);
                        let code = err_obj.get("code").and_then(|c| c.as_str()).unwrap_or("");
                        let reason = details.and_then(|d| d.get("reason")).and_then(|r| r.as_str()).unwrap_or("");
                        let msg = err_obj.get("message").and_then(|m| m.as_str()).unwrap_or(reason);

                        if is_content_filter_signal(code, msg)
                            || reason.to_ascii_lowercase().contains("content_filter")
                        {
                            out.push(SessionEvent::ContentFiltered {
                                detail: if msg.is_empty() {
                                    "云端模型触发内容安全审核或输出被截断".to_string()
                                } else {
                                    msg.to_string()
                                },
                            });
                            return Some(out);
                        }

                        // P1-08: NEVER execute partial tool calls from a truncated `incomplete` response!
                        out.push(SessionEvent::RecoverableError(format!(
                            "模型响应异常结束 (status={status}): code={code} msg={msg}"
                        )));
                        return Some(out);
                    }

                    if status == "cancelled" {
                        if let Some(u) = parsed_usage {
                            out.push(SessionEvent::Usage(u));
                        }
                        self.collected_calls.clear();
                        return Some(out);
                    }

                    if !self.collected_calls.is_empty() {
                        let raw_calls = std::mem::take(&mut self.collected_calls);
                        let all_call_ids: Vec<String> =
                            raw_calls.iter().map(|(cid, _, _)| cid.clone()).collect();
                        let mut calls = Vec::new();
                        for (call_id, name, args) in raw_calls {
                            match parse_action_from_tool_call(&name, &args) {
                                Ok((action, reason)) => {
                                    let final_reason = if reason.is_empty() {
                                        self.text_buf.trim().chars().take(100).collect()
                                    } else {
                                        reason
                                    };
                                    calls.push(ProposedToolCall {
                                        call_id,
                                        action,
                                        reason: final_reason,
                                    });
                                }
                                Err(error) => {
                                    let sibling_call_ids: Vec<String> = all_call_ids
                                        .into_iter()
                                        .filter(|cid| cid != &call_id)
                                        .collect();
                                    out.push(SessionEvent::MalformedAction {
                                        call_id,
                                        name,
                                        error,
                                        sibling_call_ids,
                                        turn: turn_for_done,
                                        usage: parsed_usage,
                                    });
                                    return Some(out);
                                }
                            }
                        }
                        // P1-05: attach usage atomically onto ToolCallsBatch
                        out.push(SessionEvent::ToolCallsBatch {
                            calls,
                            model_note: self.text_buf.trim().to_string(),
                            turn: turn_for_done,
                            usage: parsed_usage,
                        });
                    } else {
                        out.push(SessionEvent::TurnFinished {
                            summary: self.text_buf.trim().to_string(),
                            turn: turn_for_done,
                            usage: parsed_usage,
                        });
                    }
                } else {
                    out.push(SessionEvent::TurnFinished {
                        summary: self.text_buf.trim().to_string(),
                        turn: turn_for_done,
                        usage: None,
                    });
                }
            }
            "error" => {
                let err = val.get("error").unwrap_or(val);
                let code = err.get("code").and_then(|c| c.as_str()).unwrap_or("");
                let msg = err.get("message").and_then(|m| m.as_str()).unwrap_or("");
                if is_benign_protocol_error(code, msg) {
                    tracing::debug!("忽略良性服务端错误回执: code={} msg={}", code, msg);
                    return None;
                }
                if is_content_filter_signal(code, msg) {
                    out.push(SessionEvent::ContentFiltered {
                        detail: extract_error_message(val),
                    });
                } else {
                    out.push(SessionEvent::RecoverableError(extract_error_message(val)));
                }
            }
            _ => {}
        }

        Some(out)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn qwen_tools_use_nested_function_wrapper() {
        let defs = qwen_tool_definitions();
        let arr = defs.as_array().unwrap();
        assert_eq!(arr.len(), 11);
        assert!(arr[0].get("name").is_none());
        assert_eq!(arr[0].get("function").unwrap().get("name").unwrap(), "click");
        assert_eq!(
            arr[10].get("function").unwrap().get("name").unwrap(),
            "consult_planner"
        );
    }

    #[test]
    fn silence_audio_is_large_enough_for_commit() {
        let decoded = BASE64.decode(silence_audio_b64()).unwrap();
        assert_eq!(decoded.len(), 12_800); // 400ms at 16kHz mono 16-bit
    }

    #[test]
    fn oversized_jpeg_is_compressed_below_limit() {
        let mut img = image::RgbImage::new(1920, 1200);
        for (i, p) in img.pixels_mut().enumerate() {
            let v = ((i * 7919) % 255) as u8;
            *p = image::Rgb([v, 255u8.wrapping_sub(v), (i % 251) as u8]);
        }
        let mut raw = std::io::Cursor::new(Vec::new());
        let mut enc = image::codecs::jpeg::JpegEncoder::new_with_quality(&mut raw, 95);
        enc.encode(img.as_raw(), 1920, 1200, image::ExtendedColorType::Rgb8).unwrap();
        let big = raw.into_inner();
        assert!(big.len() > MAX_JPEG_RAW_BYTES);
        let small = ensure_jpeg_within_limit(&big).expect("must compress within limit");
        assert!(small.len() <= MAX_JPEG_RAW_BYTES);
        assert!(BASE64.encode(&small).len() < 262_144);
        let commit_events = build_manual_turn_commit_events(&BASE64.encode(&big)).expect("commit events");
        assert!(commit_events[1].len() <= MAX_WS_TEXT_FRAME_BYTES);
    }

    #[test]
    fn benign_cancel_error_ignored_and_tool_batch_emitted_on_done() {
        let mut p = QwenEventParser::default();
        assert!(p.handle_server_event(&json!({
            "type": "error",
            "error": { "code": "response_cancel_not_active", "message": "There is no active response to cancel." }
        })).is_none());

        p.handle_server_event(&json!({"type": "response.created"}));
        p.handle_server_event(&json!({
            "type": "response.function_call_arguments.done",
            "call_id": "call_1", "name": "click", "arguments": "{\"x\": 500, \"y\": 300}"
        }));
        let done = p.handle_server_event(&json!({
            "type": "response.done",
            "response": { "status": "completed", "usage": { "input_tokens": 100, "output_tokens": 10 } }
        })).unwrap();
        assert!(matches!(done.last(), Some(SessionEvent::ToolCallsBatch { .. })));
    }

    #[test]
    fn mixed_valid_and_malformed_batch_preserves_sibling_call_ids_and_turn_context() {
        let mut p = QwenEventParser::default();
        p.set_active_turn(TurnContext { revision: 7, turn_id: 42 });
        p.handle_server_event(&json!({"type": "response.created"}));
        p.handle_server_event(&json!({
            "type": "response.function_call_arguments.done",
            "call_id": "call_a", "name": "click", "arguments": "{\"x\": 100, \"y\": 200}"
        }));
        p.handle_server_event(&json!({
            "type": "response.function_call_arguments.done",
            "call_id": "call_b", "name": "click", "arguments": "{\"x\": 9999, \"y\": 200}"
        }));
        p.handle_server_event(&json!({
            "type": "response.function_call_arguments.done",
            "call_id": "call_c", "name": "wait", "arguments": "{\"ms\": 500}"
        }));
        let done = p.handle_server_event(&json!({
            "type": "response.done",
            "response": { "status": "completed" }
        })).unwrap();
        match done.last().unwrap() {
            SessionEvent::MalformedAction { call_id, sibling_call_ids, turn, .. } => {
                assert_eq!(call_id, "call_b");
                assert_eq!(sibling_call_ids, &vec!["call_a".to_string(), "call_c".to_string()]);
                assert_eq!(*turn, Some(TurnContext { revision: 7, turn_id: 42 }));
            }
            other => panic!("expected MalformedAction, got {other:?}"),
        }
    }

    #[test]
    fn incomplete_response_never_emits_executable_tool_batch_and_unbound_response_is_none() {
        // P1-08: truncated incomplete response with valid function_call MUST NOT emit ToolCallsBatch
        let mut p = QwenEventParser::default();
        p.bind_response(Some(TurnContext { revision: 3, turn_id: 9 }), Some("resp_1".to_string()));
        p.handle_server_event(&json!({"type": "response.created"}));
        p.handle_server_event(&json!({
            "type": "response.function_call_arguments.done",
            "call_id": "call_trunc", "name": "click", "arguments": "{\"x\": 100, \"y\": 200}"
        }));
        let evs = p.handle_server_event(&json!({
            "type": "response.done",
            "response": { "id": "resp_1", "status": "incomplete", "status_details": { "reason": "max_output_tokens" } }
        })).unwrap();
        assert!(evs.iter().any(|e| matches!(e, SessionEvent::RecoverableError(_))));
        assert!(!evs.iter().any(|e| matches!(e, SessionEvent::ToolCallsBatch { .. })));

        // P0-04: response.done without prior bind_response yields turn: None
        p.handle_server_event(&json!({
            "type": "response.function_call_arguments.done",
            "call_id": "call_unbound", "name": "click", "arguments": "{\"x\": 100, \"y\": 200}"
        }));
        let evs2 = p.handle_server_event(&json!({
            "type": "response.done",
            "response": { "status": "completed" }
        })).unwrap();
        match evs2.last().unwrap() {
            SessionEvent::ToolCallsBatch { turn, .. } => assert!(turn.is_none()),
            other => panic!("expected ToolCallsBatch with turn=None, got {other:?}"),
        }
    }

    #[test]
    fn preserve_turn_outputs_retains_and_deduplicates_tool_results_on_override() {
        let mut pre = vec![ToolResultPayload {
            call_id: "c1".to_string(),
            receipt_json: "{\"ok\":true}".to_string(),
        }];
        let superseded = Some(OutboundCmd::StartTurn {
            tool_outputs: vec![
                ToolResultPayload { call_id: "c1".to_string(), receipt_json: "{\"ok\":false}".to_string() },
                ToolResultPayload { call_id: "c2".to_string(), receipt_json: "{\"ok\":true}".to_string() },
            ],
            visual_b64: None,
            next_note: String::new(),
            turn: TurnContext::default(),
        });
        preserve_turn_outputs(superseded, &mut pre);
        assert_eq!(pre.len(), 2);
        assert_eq!(pre[0].call_id, "c1");
        assert_eq!(pre[0].receipt_json, "{\"ok\":true}");
        assert_eq!(pre[1].call_id, "c2");
    }
}
