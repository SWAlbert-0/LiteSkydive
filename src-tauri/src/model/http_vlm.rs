use async_trait::async_trait;
use base64::engine::general_purpose::STANDARD as BASE64;
use base64::Engine;
use serde_json::{json, Value};
use std::collections::HashSet;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::sync::{mpsc, Notify};
use tokio::task::JoinHandle;

use crate::config::ProviderProfile;
use crate::model::qwen_realtime::{ensure_jpeg_within_limit, qwen_tool_definitions};
use crate::model::session::{ModelSession, ToolResultPayload};
use crate::model::tools::parse_action_from_tool_call;
use crate::model::{ProposedToolCall, SessionEvent, TokenUsage, TurnContext};

const HTTP_VLM_TIMEOUT_SECS: u64 = 25;
const MAX_HISTORY_MESSAGES: usize = 20;

enum WorkerCmd {
    StartTurn {
        tool_outputs: Vec<ToolResultPayload>,
        visual_b64: String,
        user_text: String,
        turn: TurnContext,
        enqueued_gen: u64,
    },
    DeliverOutputsOnly(Vec<ToolResultPayload>),
    Cancel,
    Close,
}

fn decode_and_cap_b64(b64: &str) -> Result<String, String> {
    let bytes = BASE64
        .decode(b64)
        .map_err(|e| format!("图片 Base64 非法: {e}"))?;
    let capped = ensure_jpeg_within_limit(&bytes)?;
    Ok(BASE64.encode(capped))
}

fn build_user_vision_message(text: &str, jpeg_b64: &str) -> Value {
    json!({
        "role": "user",
        "content": [
            { "type": "text", "text": text },
            {
                "type": "image_url",
                "image_url": {
                    "url": format!("data:image/jpeg;base64,{jpeg_b64}")
                }
            }
        ]
    })
}

/// Strips inline `image_url` data URLs from older user messages so only the latest visual turn
/// carries base64 pixels, keeping token usage and upload size bounded.
pub fn prune_old_images_in_history(messages: &mut [Value]) {
    let last_img_idx = messages.iter().rposition(|m| {
        m.get("role").and_then(|r| r.as_str()) == Some("user")
            && m.get("content")
                .and_then(|c| c.as_array())
                .map(|arr| {
                    arr.iter()
                        .any(|p| p.get("type").and_then(|t| t.as_str()) == Some("image_url"))
                })
                .unwrap_or(false)
    });

    for (idx, msg) in messages.iter_mut().enumerate() {
        if Some(idx) == last_img_idx {
            continue;
        }
        if msg.get("role").and_then(|r| r.as_str()) != Some("user") {
            continue;
        }
        if let Some(arr) = msg.get_mut("content").and_then(|c| c.as_array_mut()) {
            let mut had_image = false;
            for part in arr.iter_mut() {
                if part.get("type").and_then(|t| t.as_str()) == Some("image_url") {
                    *part = json!({ "type": "text", "text": "[历史截图已省略，请以最新截图为准]" });
                    had_image = true;
                }
            }
            if had_image {
                let merged: String = arr
                    .iter()
                    .filter_map(|p| p.get("text").and_then(|t| t.as_str()))
                    .collect::<Vec<_>>()
                    .join("\n");
                msg["content"] = Value::String(merged);
            }
        }
    }
}

/// Trims oldest conversation turns beyond `max_non_system` while NEVER splitting an
/// `assistant(tool_calls)` message from its paired `tool` response messages.
pub fn trim_history_preserving_tool_pairs(history: &mut Vec<Value>, max_non_system: usize) {
    while history.len() > max_non_system {
        let cut = history
            .iter()
            .enumerate()
            .skip(1)
            .find(|(_, m)| m.get("role").and_then(|r| r.as_str()) == Some("user"))
            .map(|(i, _)| i);
        match cut {
            Some(i) if i < history.len() => {
                history.drain(0..i);
            }
            _ => break,
        }
    }
}

/// Parses an OpenAI `/chat/completions` JSON response into
/// `(normalized_assistant_history_msg, pending_call_ids, SessionEvent)`.
///
/// Safety invariants:
/// - P0-01: Rejects `finish_reason == "length"` / `"content_filter"` / abnormal stop reasons
///   BEFORE executing any tool call, even if a partial tool call JSON happens to parse cleanly.
/// - P1-03: Normalizes `tool_calls` stored in assistant history so finalized IDs and stringified
///   `arguments` always match subsequent `role:"tool"` messages; rejects duplicate `call_id` batches.
pub fn parse_chat_completion_response(
    body: &Value,
    turn: TurnContext,
) -> Result<(Option<Value>, Vec<String>, SessionEvent), String> {
    let usage = body.get("usage").and_then(|u| {
        let input = u
            .get("prompt_tokens")
            .or_else(|| u.get("input_tokens"))
            .and_then(|x| x.as_u64())?;
        let output = u
            .get("completion_tokens")
            .or_else(|| u.get("output_tokens"))
            .and_then(|x| x.as_u64())?;
        Some(TokenUsage {
            input_tokens: input,
            output_tokens: output,
        })
    });

    let choice = body
        .get("choices")
        .and_then(|c| c.as_array())
        .and_then(|arr| arr.first())
        .ok_or_else(|| "HTTP VLM 响应缺少 choices 字段".to_string())?;

    // P0-01: enforce finish_reason gate BEFORE executing any tool call
    let finish_reason = choice
        .get("finish_reason")
        .and_then(|r| r.as_str())
        .unwrap_or("")
        .trim()
        .to_ascii_lowercase();
    if finish_reason == "content_filter" {
        return Ok((
            None,
            Vec::new(),
            SessionEvent::ContentFiltered {
                detail: "HTTP VLM 响应触发服务商内容过滤 (finish_reason=content_filter)".to_string(),
            },
        ));
    }
    if finish_reason == "length" {
        return Ok((
            None,
            Vec::new(),
            SessionEvent::RecoverableError(
                "HTTP VLM 响应因达到 max_tokens 被截断 (finish_reason=length)，禁止执行未完整动作"
                    .to_string(),
            ),
        ));
    }
    if !finish_reason.is_empty()
        && !matches!(
            finish_reason.as_str(),
            "stop" | "tool_calls" | "function_call" | "end_turn"
        )
    {
        return Ok((
            None,
            Vec::new(),
            SessionEvent::RecoverableError(format!(
                "HTTP VLM 返回异常结束状态 finish_reason={finish_reason}，禁止执行动作"
            )),
        ));
    }

    let msg = choice
        .get("message")
        .ok_or_else(|| "HTTP VLM 响应缺少 message 字段".to_string())?;

    let content_text = match msg.get("content") {
        Some(Value::String(s)) => s.trim().to_string(),
        Some(Value::Array(arr)) => arr
            .iter()
            .filter_map(|p| p.get("text").and_then(|t| t.as_str()))
            .collect::<Vec<_>>()
            .join(""),
        _ => String::new(),
    };

    let raw_tool_calls = msg
        .get("tool_calls")
        .and_then(|tc| tc.as_array())
        .cloned()
        .unwrap_or_default();

    if raw_tool_calls.is_empty() {
        let hist_msg = json!({
            "role": "assistant",
            "content": content_text
        });
        return Ok((
            Some(hist_msg),
            Vec::new(),
            SessionEvent::TurnFinished {
                summary: content_text,
                turn: Some(turn),
                usage,
            },
        ));
    }

    let mut all_ids: Vec<String> = Vec::with_capacity(raw_tool_calls.len());
    let mut seen_ids: HashSet<String> = HashSet::with_capacity(raw_tool_calls.len());
    let mut normalized_tool_calls: Vec<Value> = Vec::with_capacity(raw_tool_calls.len());
    let mut parsed_calls: Vec<ProposedToolCall> = Vec::new();
    let mut malformed: Option<(String, String, String)> = None;

    for (idx, tc) in raw_tool_calls.iter().enumerate() {
        let cid = tc
            .get("id")
            .and_then(|x| x.as_str())
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| format!("http_tc_{}_{}", turn.turn_id, idx));
        // P1-03: reject duplicate call_id batches to keep history tool-call pairing strictly 1:1
        if !seen_ids.insert(cid.clone()) {
            return Ok((
                None,
                Vec::new(),
                SessionEvent::RecoverableError(format!(
                    "HTTP VLM 返回重复 tool_call_id `{cid}`，拒绝执行以保护会话一致性"
                )),
            ));
        }
        all_ids.push(cid.clone());

        let func = tc.get("function").unwrap_or(&Value::Null);
        let name = func
            .get("name")
            .and_then(|x| x.as_str())
            .unwrap_or("")
            .trim()
            .to_string();
        let args_str = match func.get("arguments") {
            Some(Value::String(s)) => s.clone(),
            Some(other) => other.to_string(),
            None => "{}".to_string(),
        };

        normalized_tool_calls.push(json!({
            "id": cid,
            "type": "function",
            "function": {
                "name": name,
                "arguments": args_str
            }
        }));

        match parse_action_from_tool_call(&name, &args_str) {
            Ok((action, reason)) => {
                parsed_calls.push(ProposedToolCall {
                    call_id: cid,
                    action,
                    reason,
                });
            }
            Err(err) => {
                if malformed.is_none() {
                    malformed = Some((cid, name, err));
                }
            }
        }
    }

    let hist_msg = json!({
        "role": "assistant",
        "content": if content_text.is_empty() { Value::Null } else { Value::String(content_text.clone()) },
        "tool_calls": normalized_tool_calls
    });

    if let Some((bad_cid, bad_name, bad_err)) = malformed {
        let sibling_call_ids: Vec<String> = all_ids
            .iter()
            .filter(|id| id.as_str() != bad_cid.as_str())
            .cloned()
            .collect();
        return Ok((
            Some(hist_msg),
            all_ids,
            SessionEvent::MalformedAction {
                call_id: bad_cid,
                name: bad_name,
                error: bad_err,
                sibling_call_ids,
                turn: Some(turn),
                usage,
            },
        ));
    }

    Ok((
        Some(hist_msg),
        all_ids,
        SessionEvent::ToolCallsBatch {
            calls: parsed_calls,
            model_note: content_text,
            turn: Some(turn),
            usage,
        },
    ))
}

/// Generic OpenAI-compatible HTTP VLM adapter implementing `ModelSession`.
/// Works with MiniCPM-V, Doubao UI-TARS, GLM-4.6V, GPT-4.1/5.4, local Ollama VLMs, etc.
pub struct HttpVlmSession {
    cmd_tx: mpsc::UnboundedSender<WorkerCmd>,
    latest_cached_frame: Arc<Mutex<Option<String>>>,
    privacy_shield_slot: Arc<Mutex<Option<Arc<AtomicBool>>>>,
    cancel_gen: Arc<AtomicU64>,
    cancel_notify: Arc<Notify>,
    closed: Arc<AtomicBool>,
    worker_handle: Mutex<Option<JoinHandle<()>>>,
}

impl Drop for HttpVlmSession {
    fn drop(&mut self) {
        self.closed.store(true, Ordering::Release);
        self.cancel_gen.fetch_add(1, Ordering::AcqRel);
        self.cancel_notify.notify_waiters();
        let _ = self.cmd_tx.send(WorkerCmd::Close);
        if let Ok(mut h) = self.worker_handle.lock() {
            if let Some(handle) = h.take() {
                handle.abort();
            }
        }
    }
}

impl HttpVlmSession {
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
        if privacy_flag
            .as_ref()
            .map(|f| f.load(Ordering::Acquire))
            .unwrap_or(false)
        {
            return Err("隐私遮蔽已开启，中止 HTTP VLM 初始化".to_string());
        }
        let api_base = provider.api_base.trim().trim_end_matches('/').to_string();
        if api_base.is_empty() {
            return Err(format!(
                "服务商 {} 缺少 OpenAI 兼容接口地址 (Base URL)",
                provider.name
            ));
        }
        let api_key = provider.api_key.trim().to_string();
        if provider.id != "ollama" && api_key.is_empty() {
            return Err(format!("请先填写 {} 的 API Key", provider.name));
        }

        let mut builder = reqwest::Client::builder()
            .timeout(Duration::from_secs(HTTP_VLM_TIMEOUT_SECS));
        let lower_base = api_base.to_ascii_lowercase();
        if lower_base.starts_with("http://127.0.0.1")
            || lower_base.starts_with("http://localhost")
            || lower_base.starts_with("http://[::1]")
        {
            builder = builder.no_proxy();
        }
        let client = builder
            .build()
            .map_err(|e| format!("初始化 HTTP VLM 客户端失败: {e}"))?;

        let endpoint = format!("{api_base}/chat/completions");
        let model_name = model.trim().to_string();
        let provider_id = provider.id.clone();

        let (event_tx, event_rx) = mpsc::unbounded_channel::<SessionEvent>();
        let (cmd_tx, mut cmd_rx) = mpsc::unbounded_channel::<WorkerCmd>();
        let latest_cached_frame: Arc<Mutex<Option<String>>> = Arc::new(Mutex::new(None));
        let privacy_shield_slot: Arc<Mutex<Option<Arc<AtomicBool>>>> =
            Arc::new(Mutex::new(privacy_flag));
        let cancel_gen = Arc::new(AtomicU64::new(0));
        let cancel_notify = Arc::new(Notify::new());
        let closed = Arc::new(AtomicBool::new(false));

        let w_priv_slot = privacy_shield_slot.clone();
        let w_cancel_gen = cancel_gen.clone();
        let w_cancel_notify = cancel_notify.clone();
        let w_closed = closed.clone();

        let worker_handle = tokio::spawn(async move {
            let mut history: Vec<Value> = Vec::new();
            let mut pending_call_ids: HashSet<String> = HashSet::new();
            let tools = qwen_tool_definitions();

            let is_privacy_shielded = || -> bool {
                w_priv_slot
                    .lock()
                    .ok()
                    .and_then(|g| g.as_ref().map(|f| f.load(Ordering::Acquire)))
                    .unwrap_or(false)
            };

            let append_tool_outputs =
                |outputs: Vec<ToolResultPayload>,
                 hist: &mut Vec<Value>,
                 pending: &mut HashSet<String>| {
                    for tr in outputs {
                        if pending.remove(&tr.call_id) {
                            hist.push(json!({
                                "role": "tool",
                                "tool_call_id": tr.call_id,
                                "content": tr.receipt_json
                            }));
                        }
                    }
                };

            while let Some(cmd) = cmd_rx.recv().await {
                match cmd {
                    WorkerCmd::DeliverOutputsOnly(outputs) => {
                        append_tool_outputs(outputs, &mut history, &mut pending_call_ids);
                    }
                    WorkerCmd::Cancel => {
                        continue;
                    }
                    WorkerCmd::Close => {
                        break;
                    }
                    WorkerCmd::StartTurn {
                        tool_outputs,
                        visual_b64,
                        user_text,
                        turn,
                        enqueued_gen,
                    } => {
                        // Always commit genuine already-executed tool outputs first.
                        append_tool_outputs(tool_outputs, &mut history, &mut pending_call_ids);

                        // P1-01: immediately discard stale queued StartTurn superseded by interrupt()
                        if w_cancel_gen.load(Ordering::Acquire) != enqueued_gen {
                            continue;
                        }

                        if is_privacy_shielded() {
                            tracing::info!(target: "http_vlm", "隐私遮蔽已开启，跳过 HTTP VLM 请求");
                            continue;
                        }

                        let capped_b64 = match decode_and_cap_b64(&visual_b64) {
                            Ok(b) => b,
                            Err(e) => {
                                let _ = event_tx.send(SessionEvent::RecoverableError(e));
                                continue;
                            }
                        };

                        // P1-02: build candidate_history transactionally so cancelled/failed turns
                        // NEVER leave orphan user messages in official `history`.
                        let mut candidate_history = history.clone();
                        let filled_dangling = !pending_call_ids.is_empty();
                        if filled_dangling {
                            for cid in &pending_call_ids {
                                candidate_history.push(json!({
                                    "role": "tool",
                                    "tool_call_id": cid,
                                    "content": "{\"ok\":false,\"code\":\"cancelled\",\"detail\":\"旧回合已被用户打断或覆盖\"}"
                                }));
                            }
                        }

                        let user_msg = build_user_vision_message(&user_text, &capped_b64);
                        candidate_history.push(user_msg);
                        trim_history_preserving_tool_pairs(
                            &mut candidate_history,
                            MAX_HISTORY_MESSAGES,
                        );
                        prune_old_images_in_history(&mut candidate_history);

                        let mut full_messages = Vec::with_capacity(candidate_history.len() + 1);
                        full_messages.push(json!({
                            "role": "system",
                            "content": system_prompt
                        }));
                        full_messages.extend(candidate_history.iter().cloned());

                        let mut req_body = json!({
                            "model": model_name,
                            "messages": full_messages,
                            "tools": tools,
                            "tool_choice": "auto",
                            "max_tokens": 1024
                        });

                        // Disable unnecessary deep thinking on DashScope HTTP VLMs for low desktop latency
                        if provider_id == "bailian" {
                            req_body["enable_thinking"] = json!(false);
                        }

                        // Final privacy & cancel check right before network dispatch
                        if is_privacy_shielded()
                            || w_cancel_gen.load(Ordering::Acquire) != enqueued_gen
                        {
                            tracing::info!(target: "http_vlm", "HTTP 请求发出前检测到隐私遮蔽或打断，中止发送");
                            continue;
                        }

                        let mut req = client.post(&endpoint).json(&req_body);
                        if !api_key.is_empty() {
                            req = req.bearer_auth(&api_key);
                        }

                        let send_fut = async {
                            let resp = req
                                .send()
                                .await
                                .map_err(|e| format!("HTTP VLM 请求失败: {e}"))?;
                            let status = resp.status();
                            let txt = resp
                                .text()
                                .await
                                .map_err(|e| format!("读取 HTTP VLM 响应体失败: {e}"))?;
                            Ok::<(reqwest::StatusCode, String), String>((status, txt))
                        };

                        // P1-01: unconditionally listen for cancel_notify with race-free enable()
                        let cancel_fut = async {
                            loop {
                                let notified = w_cancel_notify.notified();
                                tokio::pin!(notified);
                                notified.as_mut().enable();
                                if w_cancel_gen.load(Ordering::Acquire) != enqueued_gen
                                    || w_closed.load(Ordering::Acquire)
                                {
                                    return;
                                }
                                notified.await;
                            }
                        };

                        let resp_res = tokio::select! {
                            biased;
                            _ = cancel_fut => {
                                // Cancelled mid-flight; candidate_history is dropped untouched.
                                continue;
                            }
                            r = send_fut => r,
                        };

                        if w_closed.load(Ordering::Acquire) {
                            break;
                        }
                        if w_cancel_gen.load(Ordering::Acquire) != enqueued_gen {
                            continue;
                        }

                        match resp_res {
                            Ok((status, txt)) => {
                                if !status.is_success() {
                                    let preview: String = txt.chars().take(240).collect();
                                    let err_msg = format!(
                                        "HTTP VLM 返回状态 {}：{}",
                                        status.as_u16(),
                                        preview
                                    );
                                    let _ = if status.as_u16() == 401 || status.as_u16() == 403 {
                                        event_tx.send(SessionEvent::Error(err_msg))
                                    } else {
                                        event_tx.send(SessionEvent::RecoverableError(err_msg))
                                    };
                                    continue;
                                }

                                let parsed_val: Value = match serde_json::from_str(&txt) {
                                    Ok(v) => v,
                                    Err(e) => {
                                        let _ = event_tx.send(SessionEvent::RecoverableError(
                                            format!("解析 HTTP VLM JSON 失败: {e}"),
                                        ));
                                        continue;
                                    }
                                };

                                match parse_chat_completion_response(&parsed_val, turn) {
                                    Ok((hist_msg, new_ids, ev)) => {
                                        // Commit candidate_history + assistant msg ONLY on valid non-cancelled response
                                        if let Some(m) = hist_msg {
                                            if filled_dangling {
                                                pending_call_ids.clear();
                                            }
                                            history = candidate_history;
                                            history.push(m);
                                            for id in new_ids {
                                                pending_call_ids.insert(id);
                                            }
                                        }
                                        if let SessionEvent::ToolCallsBatch {
                                            ref model_note, ..
                                        } = ev
                                        {
                                            if !model_note.is_empty() {
                                                let _ = event_tx
                                                    .send(SessionEvent::Subtitle(model_note.clone()));
                                            }
                                        }
                                        if event_tx.send(ev).is_err() {
                                            break;
                                        }
                                    }
                                    Err(e) => {
                                        let _ = event_tx.send(SessionEvent::RecoverableError(e));
                                    }
                                }
                            }
                            Err(e) => {
                                let _ = event_tx.send(SessionEvent::RecoverableError(e));
                            }
                        }
                    }
                }
            }
            w_closed.store(true, Ordering::Release);
        });

        Ok((
            Self {
                cmd_tx,
                latest_cached_frame,
                privacy_shield_slot,
                cancel_gen,
                cancel_notify,
                closed,
                worker_handle: Mutex::new(Some(worker_handle)),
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
impl ModelSession for HttpVlmSession {
    fn protocol_id(&self) -> &'static str {
        "openai-http-vlm"
    }

    async fn push_frame(&self, frame_jpeg_b64: String, _is_keyframe: bool) -> Result<(), String> {
        if self.closed.load(Ordering::Acquire) {
            return Err("HTTP VLM 会话已关闭".to_string());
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
            return Err("HTTP VLM 会话已关闭".to_string());
        }
        if trigger_response {
            let frame_b64 = self.latest_frame_or_err()?;
            let enqueued_gen = self.cancel_gen.load(Ordering::Acquire);
            self.cmd_tx
                .send(WorkerCmd::StartTurn {
                    tool_outputs: Vec::new(),
                    visual_b64: frame_b64,
                    user_text: text,
                    turn,
                    enqueued_gen,
                })
                .map_err(|_| "发送 HTTP VLM 回合失败：通道已关闭".to_string())?;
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
            return Err("HTTP VLM 会话已关闭".to_string());
        }
        let visual = roi_image_b64.unwrap_or(visual_frame_b64);
        let note = if next_turn_note.trim().is_empty() {
            "以上是上一步执行回执与最新屏幕截图，请继续调用工具推进任务。".to_string()
        } else {
            next_turn_note
        };
        let enqueued_gen = self.cancel_gen.load(Ordering::Acquire);
        self.cmd_tx
            .send(WorkerCmd::StartTurn {
                tool_outputs: results,
                visual_b64: visual,
                user_text: note,
                turn,
                enqueued_gen,
            })
            .map_err(|_| "发送 HTTP VLM 工具回执失败：通道已关闭".to_string())?;
        Ok(())
    }

    async fn deliver_tool_outputs_only(&self, results: Vec<ToolResultPayload>) -> Result<(), String> {
        if results.is_empty() {
            return Ok(());
        }
        if self.closed.load(Ordering::Acquire) {
            return Err("HTTP VLM 会话已关闭".to_string());
        }
        self.cmd_tx
            .send(WorkerCmd::DeliverOutputsOnly(results))
            .map_err(|_| "补发 HTTP VLM 回执失败：通道已关闭".to_string())?;
        Ok(())
    }

    async fn interrupt(&self) -> Result<(), String> {
        self.cancel_gen.fetch_add(1, Ordering::AcqRel);
        self.cancel_notify.notify_waiters();
        if !self.closed.load(Ordering::Acquire) {
            let _ = self.cmd_tx.send(WorkerCmd::Cancel);
        }
        Ok(())
    }

    async fn close(&self) -> Result<(), String> {
        self.closed.store(true, Ordering::Release);
        self.cancel_gen.fetch_add(1, Ordering::AcqRel);
        self.cancel_notify.notify_waiters();
        let _ = self.cmd_tx.send(WorkerCmd::Close);

        let wh = self.worker_handle.lock().ok().and_then(|mut g| g.take());
        if let Some(mut handle) = wh {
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
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    fn tiny_valid_jpeg_b64() -> String {
        let mut buf = std::io::Cursor::new(Vec::new());
        let mut enc = image::codecs::jpeg::JpegEncoder::new_with_quality(&mut buf, 60);
        let img = image::RgbImage::from_pixel(4, 4, image::Rgb([120, 140, 160]));
        enc.encode(img.as_raw(), 4, 4, image::ExtendedColorType::Rgb8)
            .unwrap();
        BASE64.encode(buf.into_inner())
    }

    #[test]
    fn prune_old_images_keeps_only_latest_screenshot() {
        let mut hist = vec![
            build_user_vision_message("第一步", "OLD_B64"),
            json!({"role":"assistant","content":"好的"}),
            build_user_vision_message("第二步", "NEW_B64"),
        ];
        prune_old_images_in_history(&mut hist);
        assert!(hist[0]["content"].is_string());
        assert!(!hist[0]["content"].as_str().unwrap().contains("OLD_B64"));
        assert!(hist[2]["content"].is_array());
        assert!(hist[2]["content"][1]["image_url"]["url"]
            .as_str()
            .unwrap()
            .contains("NEW_B64"));
    }

    #[test]
    fn trim_history_never_splits_assistant_tool_call_pairs() {
        let mut hist = vec![
            json!({"role":"user","content":"u1"}),
            json!({"role":"assistant","tool_calls":[{"id":"c1"}]}),
            json!({"role":"tool","tool_call_id":"c1","content":"ok"}),
            json!({"role":"user","content":"u2"}),
            json!({"role":"assistant","content":"done"}),
        ];
        trim_history_preserving_tool_pairs(&mut hist, 3);
        assert_eq!(hist.len(), 2);
        assert_eq!(hist[0]["role"], "user");
        assert_eq!(hist[0]["content"], "u2");
    }

    #[test]
    fn parse_chat_completion_tool_call_and_usage() {
        let body = json!({
            "choices": [{
                "finish_reason": "tool_calls",
                "message": {
                    "role": "assistant",
                    "content": "准备点击保存按钮",
                    "tool_calls": [{
                        "id": "call_abc",
                        "type": "function",
                        "function": {
                            "name": "click",
                            "arguments": "{\"x\":240,\"y\":180,\"reason\":\"点击保存\"}"
                        }
                    }]
                }
            }],
            "usage": {
                "prompt_tokens": 1200,
                "completion_tokens": 45
            }
        });
        let turn = TurnContext {
            revision: 5,
            turn_id: 9,
        };
        let (hist_msg, ids, ev) = parse_chat_completion_response(&body, turn).unwrap();
        assert!(hist_msg.is_some());
        assert_eq!(ids, vec!["call_abc".to_string()]);
        match ev {
            SessionEvent::ToolCallsBatch {
                calls,
                model_note,
                turn: t,
                usage,
            } => {
                assert_eq!(t, Some(turn));
                assert_eq!(model_note, "准备点击保存按钮");
                assert_eq!(calls.len(), 1);
                assert!(matches!(calls[0].action, Action::Click { x, y, .. } if (x - 240.0).abs() < 0.01 && (y - 180.0).abs() < 0.01));
                let u = usage.unwrap();
                assert_eq!(u.input_tokens, 1200);
                assert_eq!(u.output_tokens, 45);
            }
            other => panic!("unexpected event: {other:?}"),
        }
    }

    #[test]
    fn truncated_length_and_content_filter_responses_never_execute_tool_calls() {
        let turn = TurnContext {
            revision: 2,
            turn_id: 4,
        };
        let truncated = json!({
            "choices": [{
                "finish_reason": "length",
                "message": {
                    "role": "assistant",
                    "tool_calls": [{
                        "id": "call_trunc",
                        "type": "function",
                        "function": {
                            "name": "click",
                            "arguments": "{\"x\":500,\"y\":500,\"reason\":\"点击按钮\"}"
                        }
                    }]
                }
            }]
        });
        let (hist_msg, ids, ev) = parse_chat_completion_response(&truncated, turn).unwrap();
        assert!(hist_msg.is_none());
        assert!(ids.is_empty());
        assert!(matches!(ev, SessionEvent::RecoverableError(_)));

        let filtered = json!({
            "choices": [{
                "finish_reason": "content_filter",
                "message": {
                    "role": "assistant",
                    "tool_calls": [{
                        "id": "call_filt",
                        "type": "function",
                        "function": { "name": "click", "arguments": "{\"x\":100,\"y\":100}" }
                    }]
                }
            }]
        });
        let (hist_msg2, ids2, ev2) = parse_chat_completion_response(&filtered, turn).unwrap();
        assert!(hist_msg2.is_none());
        assert!(ids2.is_empty());
        assert!(matches!(ev2, SessionEvent::ContentFiltered { .. }));
    }

    #[test]
    fn normalizes_missing_id_object_arguments_and_rejects_duplicate_ids() {
        let turn = TurnContext {
            revision: 1,
            turn_id: 3,
        };
        let obj_args = json!({
            "choices": [{
                "finish_reason": "tool_calls",
                "message": {
                    "role": "assistant",
                    "tool_calls": [{
                        "function": {
                            "name": "click",
                            "arguments": { "x": 500, "y": 500 }
                        }
                    }]
                }
            }]
        });
        let (hist_msg, ids, ev) = parse_chat_completion_response(&obj_args, turn).unwrap();
        assert_eq!(ids, vec!["http_tc_3_0".to_string()]);
        let hm = hist_msg.unwrap();
        assert_eq!(hm["tool_calls"][0]["id"], "http_tc_3_0");
        assert!(hm["tool_calls"][0]["function"]["arguments"].is_string());
        assert!(matches!(ev, SessionEvent::ToolCallsBatch { .. }));

        let dup_ids = json!({
            "choices": [{
                "finish_reason": "tool_calls",
                "message": {
                    "role": "assistant",
                    "tool_calls": [
                        { "id": "dup", "function": { "name": "wait", "arguments": "{\"ms\":500}" } },
                        { "id": "dup", "function": { "name": "wait", "arguments": "{\"ms\":500}" } }
                    ]
                }
            }]
        });
        let (hm_dup, ids_dup, ev_dup) = parse_chat_completion_response(&dup_ids, turn).unwrap();
        assert!(hm_dup.is_none());
        assert!(ids_dup.is_empty());
        assert!(matches!(ev_dup, SessionEvent::RecoverableError(_)));
    }

    #[tokio::test]
    async fn interrupt_cancels_slow_http_request_and_keeps_history_clean() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let captured_second_body = Arc::new(Mutex::new(String::new()));
        let cap_clone = captured_second_body.clone();

        let server = tokio::spawn(async move {
            let mut req_idx = 0usize;
            while let Ok((mut sock, _)) = listener.accept().await {
                req_idx += 1;
                let cap = cap_clone.clone();
                if req_idx == 1 {
                    // Request 1: stall for 10s in its own task so Request 2 can be accepted immediately
                    tokio::spawn(async move {
                        let mut buf = vec![0u8; 8192];
                        let _ = sock.read(&mut buf).await;
                        tokio::time::sleep(Duration::from_secs(10)).await;
                    });
                } else {
                    tokio::spawn(async move {
                        let mut full = Vec::new();
                        let mut tmp = vec![0u8; 8192];
                        loop {
                            match tokio::time::timeout(
                                Duration::from_millis(200),
                                sock.read(&mut tmp),
                            )
                            .await
                            {
                                Ok(Ok(0)) | Err(_) => break,
                                Ok(Ok(n)) => {
                                    full.extend_from_slice(&tmp[..n]);
                                    let text = String::from_utf8_lossy(&full);
                                    if let Some(idx) = text.find("\r\n\r\n") {
                                        if text[idx + 4..].contains("\"model\"") {
                                            break;
                                        }
                                    }
                                }
                                Ok(Err(_)) => break,
                            }
                        }
                        let req_str = String::from_utf8_lossy(&full).to_string();
                        *cap.lock().unwrap() = req_str;

                        let body = json!({
                            "choices": [{
                                "finish_reason": "tool_calls",
                                "message": {
                                    "role": "assistant",
                                    "tool_calls": [{
                                        "id": "call_b",
                                        "type": "function",
                                        "function": {
                                            "name": "finish",
                                            "arguments": "{\"status\":\"completed\",\"summary\":\"B完成\"}"
                                        }
                                    }]
                                }
                            }]
                        })
                        .to_string();
                        let resp = format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                            body.len(),
                            body
                        );
                        let _ = sock.write_all(resp.as_bytes()).await;
                    });
                    break;
                }
            }
        });

        let provider = ProviderProfile {
            id: "ollama".to_string(),
            name: "LocalMock".to_string(),
            api_base: format!("http://{addr}/v1"),
            ws_host: String::new(),
            api_key: String::new(),
            workspace_id: String::new(),
            cached_models: Vec::new(),
        };

        let (session, mut events) =
            HttpVlmSession::connect(&provider, "mock-vlm", "sys".to_string())
                .await
                .unwrap();
        session.push_frame(tiny_valid_jpeg_b64(), true).await.unwrap();

        let t0 = std::time::Instant::now();
        session
            .send_user_text(
                "过期任务A_SHOULD_NOT_REMAIN".to_string(),
                true,
                TurnContext {
                    revision: 1,
                    turn_id: 1,
                },
            )
            .await
            .unwrap();
        tokio::time::sleep(Duration::from_millis(60)).await;

        // Interrupt slow request A and immediately issue new turn B
        session.interrupt().await.unwrap();
        let turn_b = TurnContext {
            revision: 2,
            turn_id: 2,
        };
        session
            .send_user_text("新任务B".to_string(), true, turn_b)
            .await
            .unwrap();

        let ev = tokio::time::timeout(Duration::from_secs(2), events.recv())
            .await
            .expect("must not stall 10s on cancelled request A")
            .unwrap();
        assert!(
            t0.elapsed() < Duration::from_secs(2),
            "cancel took too long: {:?}",
            t0.elapsed()
        );
        assert!(matches!(
            ev,
            SessionEvent::ToolCallsBatch { turn: Some(t), .. } if t == turn_b
        ));

        let second_req = captured_second_body.lock().unwrap().clone();
        assert!(second_req.contains("新任务B"));
        assert!(
            !second_req.contains("过期任务A_SHOULD_NOT_REMAIN"),
            "cancelled turn A leaked into turn B history: {second_req}"
        );

        let _ = session.close().await;
        server.abort();
    }
}
