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
        // Find a safe cut index >= 1 where the remaining slice starts with a `user` message.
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

/// Parses an OpenAI `/chat/completions` JSON response into `(assistant_history_msg, pending_call_ids, SessionEvent)`.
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
    let mut parsed_calls: Vec<ProposedToolCall> = Vec::new();
    let mut malformed: Option<(String, String, String)> = None;

    for (idx, tc) in raw_tool_calls.iter().enumerate() {
        let cid = tc
            .get("id")
            .and_then(|x| x.as_str())
            .map(|s| s.to_string())
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| format!("http_tc_{}_{}", turn.turn_id, idx));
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
        "tool_calls": raw_tool_calls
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

        let client = reqwest::Client::builder()
            .timeout(Duration::from_secs(HTTP_VLM_TIMEOUT_SECS))
            .build()
            .map_err(|e| format!("初始化 HTTP VLM 客户端失败: {e}"))?;

        let endpoint = format!("{api_base}/chat/completions");
        let model_name = model.trim().to_string();
        let provider_id = provider.id.clone();

        let (event_tx, event_rx) = mpsc::unbounded_channel::<SessionEvent>();
        let (cmd_tx, mut cmd_rx) = mpsc::unbounded_channel::<WorkerCmd>();
        let latest_cached_frame: Arc<Mutex<Option<String>>> = Arc::new(Mutex::new(None));
        let privacy_shield_slot: Arc<Mutex<Option<Arc<AtomicBool>>>> = Arc::new(Mutex::new(None));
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
                    } => {
                        append_tool_outputs(tool_outputs, &mut history, &mut pending_call_ids);

                        if is_privacy_shielded() {
                            tracing::info!(target: "http_vlm", "隐私遮蔽已开启，跳过 HTTP VLM 请求");
                            continue;
                        }

                        // Ensure no dangling unanswered tool_calls remain before appending a new user message.
                        if !pending_call_ids.is_empty() {
                            let leftovers: Vec<String> = pending_call_ids.drain().collect();
                            for cid in leftovers {
                                history.push(json!({
                                    "role": "tool",
                                    "tool_call_id": cid,
                                    "content": "{\"ok\":false,\"code\":\"cancelled\",\"detail\":\"旧回合已被用户打断或覆盖\"}"
                                }));
                            }
                        }

                        let capped_b64 = match decode_and_cap_b64(&visual_b64) {
                            Ok(b) => b,
                            Err(e) => {
                                let _ = event_tx.send(SessionEvent::RecoverableError(e));
                                continue;
                            }
                        };

                        let user_msg = build_user_vision_message(&user_text, &capped_b64);
                        history.push(user_msg);
                        trim_history_preserving_tool_pairs(&mut history, MAX_HISTORY_MESSAGES);
                        prune_old_images_in_history(&mut history);

                        let mut full_messages = Vec::with_capacity(history.len() + 1);
                        full_messages.push(json!({
                            "role": "system",
                            "content": system_prompt
                        }));
                        full_messages.extend(history.iter().cloned());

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

                        // Final privacy check right before network dispatch
                        if is_privacy_shielded() {
                            let _ = history.pop();
                            tracing::info!(target: "http_vlm", "HTTP 请求发出前检测到隐私遮蔽开启，中止发送");
                            continue;
                        }

                        let gen_before = w_cancel_gen.load(Ordering::Acquire);
                        let mut req = client.post(&endpoint).json(&req_body);
                        if !api_key.is_empty() {
                            req = req.bearer_auth(&api_key);
                        }

                        let send_fut = async {
                            let resp = req.send().await.map_err(|e| format!("HTTP VLM 请求失败: {e}"))?;
                            let status = resp.status();
                            let txt = resp
                                .text()
                                .await
                                .map_err(|e| format!("读取 HTTP VLM 响应体失败: {e}"))?;
                            Ok::<(reqwest::StatusCode, String), String>((status, txt))
                        };

                        let resp_res = tokio::select! {
                            biased;
                            _ = w_cancel_notify.notified(), if w_cancel_gen.load(Ordering::Acquire) != gen_before => {
                                // Interrupted mid-flight; remove unsent/cancelled user prompt only if nothing came back.
                                continue;
                            }
                            r = send_fut => r,
                        };

                        if w_closed.load(Ordering::Acquire) {
                            break;
                        }
                        if w_cancel_gen.load(Ordering::Acquire) != gen_before {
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
                                        if let Some(m) = hist_msg {
                                            history.push(m);
                                        }
                                        for id in new_ids {
                                            pending_call_ids.insert(id);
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
            self.cmd_tx
                .send(WorkerCmd::StartTurn {
                    tool_outputs: Vec::new(),
                    visual_b64: frame_b64,
                    user_text: text,
                    turn,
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
        self.cmd_tx
            .send(WorkerCmd::StartTurn {
                tool_outputs: results,
                visual_b64: visual,
                user_text: note,
                turn,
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
}
