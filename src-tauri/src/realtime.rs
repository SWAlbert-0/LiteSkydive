
use crate::usage::{extract_realtime_usage_detail, record_role_usage, StageTimings};
use crate::video_stream::global_video_hub;
use crate::AppState;
use base64::Engine;
use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};
use futures_util::{SinkExt, StreamExt};
use std::collections::VecDeque;
use std::sync::{
    atomic::{AtomicBool, Ordering},
    Arc, Mutex,
};
use std::time::Duration;
use tauri::{AppHandle, Emitter, Manager};
use tokio::sync::mpsc;
use tokio_tungstenite::{
    connect_async,
    tungstenite::{client::IntoClientRequest, http::HeaderValue, Message},
};

pub struct VoiceSessionHandle {
    pub stop_flag: Arc<AtomicBool>,
}

fn resample_linear(input: &[f32], src_rate: u32, dst_rate: u32) -> Vec<f32> {
    if input.is_empty() || src_rate == 0 || dst_rate == 0 {
        return Vec::new();
    }
    if src_rate == dst_rate {
        return input.to_vec();
    }
    let ratio = (src_rate as f64) / (dst_rate as f64);
    let out_len = ((input.len() as f64) / ratio).round().max(1.0) as usize;
    let mut out = Vec::with_capacity(out_len);
    for i in 0..out_len {
        let pos = (i as f64) * ratio;
        let idx = pos.floor() as usize;
        let frac = (pos - (idx as f64)) as f32;
        let s0 = input[idx.min(input.len() - 1)];
        let s1 = input[(idx + 1).min(input.len() - 1)];
        out.push(s0 + (s1 - s0) * frac);
    }
    out
}

pub fn start_voice_session(app: AppHandle) -> Result<(), String> {
    let state = app.state::<AppState>();
    let mut cfg = state.config.lock().unwrap().clone();
    cfg.normalize();
    let rt_ep = cfg.resolve_role("realtime");
    if !rt_ep.has_credentials() || rt_ep.ws_host.is_empty() {
        return Err("请先在设置中配置支持实时语音流的服务商（如百炼或 OpenAI）的 API Key".to_string());
    }

    // Stop any previous voice session first
    stop_voice_session(&app);

    let stop_flag = Arc::new(AtomicBool::new(false));
    {
        let mut guard = state.voice_session.lock().unwrap();
        *guard = Some(VoiceSessionHandle {
            stop_flag: stop_flag.clone(),
        });
    }
    {
        let mut rt = state.runtime.lock().unwrap();
        rt.voice_active = true;
        rt.command_bar_open = true;
        rt.status_message = format!("正在连接实时语音 ({})...", cfg.realtime_model);
    }
    state.sync_runtime_and_ui(&app);

    let app_clone = app.clone();
    let stop_clone = stop_flag.clone();
    tauri::async_runtime::spawn(async move {
        if let Err(e) = run_voice_loop(app_clone.clone(), cfg, stop_clone).await {
            let st = app_clone.state::<AppState>();
            {
                let mut rt = st.runtime.lock().unwrap();
                rt.voice_active = false;
                rt.status_message = format!("实时语音已断开：{e}");
            }
            st.sync_runtime_and_ui(&app_clone);
        } else {
            let st = app_clone.state::<AppState>();
            {
                let mut rt = st.runtime.lock().unwrap();
                rt.voice_active = false;
                rt.status_message = "实时语音已关闭".to_string();
            }
            st.sync_runtime_and_ui(&app_clone);
        }
    });

    Ok(())
}

pub fn stop_voice_session(app: &AppHandle) {
    let state = app.state::<AppState>();
    if let Some(handle) = state.voice_session.lock().unwrap().take() {
        handle.stop_flag.store(true, Ordering::SeqCst);
    }
    {
        let mut rt = state.runtime.lock().unwrap();
        if rt.voice_active {
            rt.voice_active = false;
            rt.status_message = "实时语音已停止".to_string();
        }
    }
    state.sync_runtime_and_ui(app);
}

async fn run_voice_loop(
    app: AppHandle,
    cfg: crate::config::AppConfig,
    stop_flag: Arc<AtomicBool>,
) -> Result<(), String> {
    let rt_ep = cfg.resolve_role("realtime");
    let ws_url = rt_ep.realtime_ws_url();
    let mut req = ws_url
        .into_client_request()
        .map_err(|e| format!("构造 WebSocket 请求失败: {e}"))?;
    let auth_val = HeaderValue::from_str(&format!("Bearer {}", rt_ep.api_key))
        .map_err(|e| format!("构造 Authorization 头失败: {e}"))?;
    req.headers_mut().insert("Authorization", auth_val);
    if rt_ep.provider_id == "openai" {
        req.headers_mut()
            .insert("OpenAI-Beta", HeaderValue::from_static("realtime=v1"));
    }

    let (ws_stream, _) = connect_async(req)
        .await
        .map_err(|e| format!("连接百炼 Realtime WebSocket 失败: {e}"))?;
    let (mut ws_write, mut ws_read) = ws_stream.split();

    // Send session.update with Tina voice, semantic_vad, and desktop_task tool
    let session_update = serde_json::json!({
        "event_id": "skydive_init",
        "type": "session.update",
        "session": {
            "modalities": ["text", "audio"],
            "voice": cfg.realtime_voice,
            "input_audio_format": "pcm16",
            "output_audio_format": "pcm16",
            "instructions": "你是运行在用户 Windows 电脑上的实时多模态助手 LiteSkydive。你能实时听用户说话并看到桌面画面。回答要极简、口语化、自然。当用户要求点击、输入、打开软件、查找界面按钮或操作电脑时，立即调用 desktop_task 工具并把清晰的任务指令传入。",
            "turn_detection": { "type": cfg.vad_mode },
            "tools": [
                {
                    "type": "function",
                    "name": "desktop_task",
                    "description": "在用户 Windows 电脑桌面上执行实际点击、打字、快捷键或高亮引导任务",
                    "parameters": {
                        "type": "object",
                        "properties": {
                            "instruction": {
                                "type": "string",
                                "description": "需要执行的完整桌面操作指令"
                            }
                        },
                        "required": ["instruction"]
                    }
                }
            ]
        }
    });
    ws_write
        .send(Message::Text(session_update.to_string().into()))
        .await
        .map_err(|e| format!("发送 session.update 失败: {e}"))?;

    {
        let st = app.state::<AppState>();
        let mut rt = st.runtime.lock().unwrap();
        rt.status_message = "🎤 实时语音已连接 — 直接开口说话，随时可插话打断".to_string();
        st.sync_runtime_and_ui(&app);
    }

    // Channel for outbound WS messages (audio chunks, screen frames, tool outputs)
    let (out_tx, mut out_rx) = mpsc::channel::<String>(64);
    let audio_primed = Arc::new(AtomicBool::new(false));
    let _video_lease = global_video_hub().acquire_lease();

    // Playback ring buffer (f32 mono at output device sample rate)
    let play_buf: Arc<Mutex<VecDeque<f32>>> = Arc::new(Mutex::new(VecDeque::with_capacity(48000)));
    let output_rate: Arc<Mutex<u32>> = Arc::new(Mutex::new(24000));

    // Spawn dedicated OS audio thread (cpal Stream is !Send)
    let stop_audio = stop_flag.clone();
    let out_tx_mic = out_tx.clone();
    let play_buf_audio = play_buf.clone();
    let output_rate_audio = output_rate.clone();
    let audio_primed_mic = audio_primed.clone();
    std::thread::spawn(move || {
        let host = cpal::default_host();

        // 1. Setup Speaker Output Stream
        let _out_stream = host.default_output_device().and_then(|dev| {
            let cfg_out = dev.default_output_config().ok()?;
            let sr = cfg_out.sample_rate().0;
            let channels = cfg_out.channels() as usize;
            *output_rate_audio.lock().unwrap() = sr;
            let pb = play_buf_audio.clone();
            let stream = dev
                .build_output_stream(
                    &cfg_out.into(),
                    move |data: &mut [f32], _| {
                        let mut q = pb.lock().unwrap();
                        for frame in data.chunks_mut(channels) {
                            let sample = q.pop_front().unwrap_or(0.0);
                            for ch in frame.iter_mut() {
                                *ch = sample;
                            }
                        }
                    },
                    |_| {},
                    None,
                )
                .ok()?;
            let _ = stream.play();
            Some(stream)
        });

        // 2. Setup Microphone Input Stream (chunked to ~100ms 16kHz PCM16)
        let _in_stream = host.default_input_device().and_then(|dev| {
            let cfg_in = dev.default_input_config().ok()?;
            let src_sr = cfg_in.sample_rate().0;
            let channels = cfg_in.channels() as usize;
            let acc: Arc<Mutex<Vec<f32>>> = Arc::new(Mutex::new(Vec::new()));
            let chunk_samples = (src_sr as usize / 10).max(1600); // ~100ms
            let acc_cb = acc.clone();
            let tx_cb = out_tx_mic.clone();
            let stop_cb = stop_audio.clone();
            let primed_cb = audio_primed_mic.clone();

            let stream = dev
                .build_input_stream(
                    &cfg_in.into(),
                    move |data: &[f32], _| {
                        if stop_cb.load(Ordering::Relaxed) {
                            return;
                        }
                        let mut buf = acc_cb.lock().unwrap();
                        for frame in data.chunks(channels) {
                            let mono = frame.iter().copied().sum::<f32>() / (channels as f32);
                            buf.push(mono);
                        }
                        if buf.len() >= chunk_samples {
                            let slice: Vec<f32> = buf.drain(..chunk_samples).collect();
                            let resampled = resample_linear(&slice, src_sr, 16000);
                            let mut pcm_bytes = Vec::with_capacity(resampled.len() * 2);
                            for s in resampled {
                                let v = (s.clamp(-1.0, 1.0) * 32767.0) as i16;
                                pcm_bytes.extend_from_slice(&v.to_le_bytes());
                            }
                            let b64 = base64::engine::general_purpose::STANDARD.encode(&pcm_bytes);
                            let msg = serde_json::json!({
                                "type": "input_audio_buffer.append",
                                "audio": b64
                            })
                            .to_string();
                            if tx_cb.try_send(msg).is_ok() {
                                primed_cb.store(true, Ordering::Release);
                            }
                        }
                    },
                    |_| {},
                    None,
                )
                .ok()?;
            let _ = stream.play();
            Some(stream)
        });

        while !stop_audio.load(Ordering::Relaxed) {
            std::thread::sleep(Duration::from_millis(80));
        }
    });

    // Periodic GPU DXGI screen frame pusher (~0.85 FPS) so Omni sees desktop live
    // Enforces Bailian's audio-before-image rule (sends silence primer if mic hasn't pushed yet)
    let stop_vid = stop_flag.clone();
    let out_tx_vid = out_tx.clone();
    let app_vid = app.clone();
    let audio_primed_vid = audio_primed.clone();
    tauri::async_runtime::spawn(async move {
        let mut interval = tokio::time::interval(Duration::from_millis(1200));
        let hub = global_video_hub();
        let silence_b64 = base64::engine::general_purpose::STANDARD.encode(vec![0u8; 3200]);
        while !stop_vid.load(Ordering::Relaxed) {
            interval.tick().await;
            let privacy = app_vid.state::<AppState>().runtime.lock().unwrap().privacy_shield;
            if privacy {
                continue;
            }
            if !audio_primed_vid.load(Ordering::Acquire) {
                let primer = serde_json::json!({
                    "type": "input_audio_buffer.append",
                    "audio": &silence_b64
                })
                .to_string();
                let _ = out_tx_vid.try_send(primer);
                audio_primed_vid.store(true, Ordering::Release);
            }
            let hub_clone = hub.clone();
            if let Ok(Ok(c)) =
                tokio::task::spawn_blocking(move || hub_clone.grab_latest_jpeg(960, 78)).await
            {
                if let Some(b64) = c.data_url.strip_prefix("data:image/jpeg;base64,") {
                    let msg = serde_json::json!({
                        "type": "input_image_buffer.append",
                        "image": b64
                    })
                    .to_string();
                    let _ = out_tx_vid.try_send(msg);
                }
            }
        }
    });

    // Outbound WS writer task
    let stop_writer = stop_flag.clone();
    let writer_task = tauri::async_runtime::spawn(async move {
        while !stop_writer.load(Ordering::Relaxed) {
            tokio::select! {
                Some(txt) = out_rx.recv() => {
                    if ws_write.send(Message::Text(txt.into())).await.is_err() {
                        break;
                    }
                }
                _ = tokio::time::sleep(Duration::from_millis(100)) => {}
            }
        }
        let _ = ws_write.close().await;
    });

    // Inbound WS reader loop
    let mut live_transcript = String::new();
    while !stop_flag.load(Ordering::Relaxed) {
        let next_msg = tokio::time::timeout(Duration::from_millis(200), ws_read.next()).await;
        let msg = match next_msg {
            Ok(Some(Ok(m))) => m,
            Ok(Some(Err(e))) => return Err(format!("WebSocket 读取错误: {e}")),
            Ok(None) => break,
            Err(_) => continue,
        };

        if let Message::Text(txt) = msg {
            if let Ok(val) = serde_json::from_str::<serde_json::Value>(&txt) {
                let evt_type = val.get("type").and_then(|v| v.as_str()).unwrap_or("");
                match evt_type {
                    "input_audio_buffer.speech_started" => {
                        // Instant barge-in: clear playback audio immediately
                        play_buf.lock().unwrap().clear();
                        live_transcript.clear();
                        let _ = app.emit("voice-transcript", "🎤 正在聆听你的指令...");
                    }
                    "response.audio.delta" => {
                        if let Some(b64) = val.get("delta").and_then(|v| v.as_str()) {
                            if let Ok(raw) = base64::engine::general_purpose::STANDARD.decode(b64) {
                                let mut samples_24k = Vec::with_capacity(raw.len() / 2);
                                for chunk in raw.chunks_exact(2) {
                                    let s = i16::from_le_bytes([chunk[0], chunk[1]]) as f32 / 32768.0;
                                    samples_24k.push(s);
                                }
                                let dst_sr = *output_rate.lock().unwrap();
                                let resampled = resample_linear(&samples_24k, 24000, dst_sr);
                                let mut q = play_buf.lock().unwrap();
                                for s in resampled {
                                    q.push_back(s);
                                }
                            }
                        }
                    }
                    "response.audio_transcript.delta" | "response.text.delta" => {
                        if let Some(delta) = val.get("delta").and_then(|v| v.as_str()) {
                            live_transcript.push_str(delta);
                            let _ = app.emit("voice-transcript", live_transcript.clone());
                        }
                    }
                    "response.done" => {
                        let detail = extract_realtime_usage_detail(&val);
                        if detail.input_tokens > 0 || detail.output_tokens > 0 {
                            record_role_usage(Some(&app), &rt_ep.provider_id, &rt_ep.model, detail, 0);
                            let t = StageTimings {
                                task_id: 0,
                                role: "voice",
                                session_reused: true,
                                input_tokens: detail.input_tokens,
                                output_tokens: detail.output_tokens,
                                cached_tokens: detail.cached_tokens,
                                ..Default::default()
                            };
                            crate::agent::append_agent_log(&t.format_log());
                        }
                        live_transcript.clear();
                    }
                    "response.function_call_arguments.done" => {
                        let call_id = val
                            .get("call_id")
                            .and_then(|v| v.as_str())
                            .unwrap_or("call_1")
                            .to_string();
                        let args_str = val
                            .get("arguments")
                            .and_then(|v| v.as_str())
                            .unwrap_or("{}");
                        if let Ok(args_json) = serde_json::from_str::<serde_json::Value>(args_str) {
                            if let Some(instr) =
                                args_json.get("instruction").and_then(|v| v.as_str())
                            {
                                let instr_owned = instr.to_string();
                                let app_t = app.clone();
                                let tx_t = out_tx.clone();
                                let stop_cb = stop_flag.clone();
                                let run = crate::lifecycle::submit(app_t, instr_owned);
                                tauri::async_runtime::spawn(async move {
                                    let res_text =
                                        run.await.unwrap_or_else(|e| format!("执行失败：{e}"));
                                    if stop_cb.load(Ordering::SeqCst) {
                                        return;
                                    }
                                    let item_msg = serde_json::json!({
                                        "type": "conversation.item.create",
                                        "item": {
                                            "type": "function_call_output",
                                            "call_id": call_id,
                                            "output": res_text
                                        }
                                    })
                                    .to_string();
                                    let _ = tx_t.send(item_msg).await;
                                    if stop_cb.load(Ordering::SeqCst) {
                                        return;
                                    }
                                    let resp_msg =
                                        serde_json::json!({ "type": "response.create" })
                                            .to_string();
                                    let _ = tx_t.send(resp_msg).await;
                                });
                            }
                        }
                    }
                    "error" => {
                        let emsg = val
                            .pointer("/error/message")
                            .and_then(|v| v.as_str())
                            .unwrap_or("Realtime 服务端错误");
                        let _ = app.emit("voice-transcript", format!("⚠ {emsg}"));
                    }
                    _ => {}
                }
            }
        }
    }

    stop_flag.store(true, Ordering::SeqCst);
    let _ = writer_task.await;
    Ok(())
}
