use base64::engine::general_purpose::STANDARD as BASE64;
use base64::Engine;
use futures_util::{SinkExt, StreamExt};
use serde_json::{json, Value};
use std::time::Duration;
use tokio_tungstenite::tungstenite::client::IntoClientRequest;
use tokio_tungstenite::tungstenite::http::HeaderValue;
use tokio_tungstenite::tungstenite::Message;

#[tokio::main]
async fn main() {
    let cfg = liteskydive_lib::config::load_config();
    let provider = cfg.providers.iter().find(|p| p.id == "bailian").expect("bailian");
    let model = std::env::args().nth(1).unwrap_or_else(|| cfg.controller_model.clone());
    let ws_host = std::env::args().nth(2).unwrap_or_else(|| provider.ws_host.clone());
    let ws_url = format!("{}?model={}", ws_host, model);
    println!("Connecting to {}...", ws_url.replace(&model, model.as_str()));

    let mut req = ws_url.as_str().into_client_request().unwrap();
    req.headers_mut().insert(
        "Authorization",
        HeaderValue::from_str(&format!("Bearer {}", provider.api_key)).unwrap(),
    );

    let (ws, _) = tokio_tungstenite::connect_async(req).await.expect("connect");
    let (mut sink, mut stream) = ws.split();

    // Read session.created
    if let Ok(Some(Ok(msg))) = tokio::time::timeout(Duration::from_secs(5), stream.next()).await {
        println!("[RECV init] {}", summarize_msg(&msg));
    }

    let mut tools = liteskydive_lib::model::tools::realtime_tool_definitions();
    // Wrap into DashScope nested function format
    for t in tools.as_array_mut().unwrap().iter_mut() {
        let name = t.get("name").unwrap().clone();
        let desc = t.get("description").unwrap().clone();
        let params = t.get("parameters").unwrap().clone();
        *t = json!({
            "type": "function",
            "function": { "name": name, "description": desc, "parameters": params }
        });
    }

    let update = json!({
        "type": "session.update",
        "session": {
            "modalities": ["text"],
            "instructions": "你是 Windows 桌面操控助手。用户会通过文字指令交代任务，通过实时图片观察桌面。你必须通过调用提供的工具函数（如 click, type_text, press_key, finish）来操控电脑完成任务。当确认任务完成时调用 finish。",
            "turn_detection": Value::Null,
            "tools": tools,
            "tool_choice": "auto",
            "max_tokens": 2048
        }
    });
    sink.send(Message::Text(update.to_string().into())).await.unwrap();

    // Wait for session.updated or error
    for _ in 0..5 {
        match tokio::time::timeout(Duration::from_secs(5), stream.next()).await {
            Ok(Some(Ok(msg))) => {
                let s = summarize_msg(&msg);
                println!("[RECV after session.update] {}", s);
                if s.contains("session.updated") || s.contains("\"error\"") {
                    break;
                }
            }
            other => {
                println!("Timeout waiting session.updated (got_some={:?})", other.is_ok());
                break;
            }
        }
    }

    // Capture screenshot resized to 1280 width, then ensure JPEG < 170KB
    let raw = liteskydive_lib::platform::capture::capture_raw_frame("primary").expect("capture");
    let mut quality = 80u8;
    let jpeg = loop {
        let (bytes, w, h) = liteskydive_lib::platform::capture::encode_rgb_to_jpeg_bytes(&raw.rgb, 1280, quality).unwrap();
        println!("JPEG size: {} bytes ({} KB base64), {}x{}, quality={}", bytes.len(), bytes.len()*4/3/1024, w, h, quality);
        if bytes.len() * 4 / 3 < 230 * 1024 || quality <= 40 {
            break bytes;
        }
        quality -= 10;
    };
    let img_b64 = BASE64.encode(&jpeg);

    // 1. Append 100ms silence PCM16 16kHz mono (3200 bytes of zeros)
    let silence = BASE64.encode(vec![0u8; 3200]);
    sink.send(Message::Text(json!({"type":"input_audio_buffer.append","audio":silence}).to_string().into())).await.unwrap();
    // 2. Append image
    sink.send(Message::Text(json!({"type":"input_image_buffer.append","image":img_b64}).to_string().into())).await.unwrap();
    // 3. Commit audio+image
    sink.send(Message::Text(json!({"type":"input_audio_buffer.commit"}).to_string().into())).await.unwrap();

    // Drain committed events briefly
    let deadline = tokio::time::Instant::now() + Duration::from_secs(3);
    while tokio::time::Instant::now() < deadline {
        if let Ok(Some(Ok(msg))) = tokio::time::timeout(Duration::from_millis(500), stream.next()).await {
            println!("[RECV commit] {}", summarize_msg(&msg));
        } else {
            break;
        }
    }

    // 4. Trigger response with per-response instructions
    sink.send(Message::Text(json!({
        "type": "response.create",
        "response": {
            "modalities": ["text"],
            "instructions": format!("当前用户任务：打开记事本并输入一行 Hello LiteSkydive。请根据最新截图立即调用一个工具执行第一步操作。")
        }
    }).to_string().into())).await.unwrap();

    println!("=== Waiting for model response ===");
    let mut call_id_opt = None;
    let deadline = tokio::time::Instant::now() + Duration::from_secs(25);
    while tokio::time::Instant::now() < deadline {
        match tokio::time::timeout(Duration::from_millis(5000), stream.next()).await {
            Ok(Some(Ok(msg))) => {
                let s = msg.to_text().unwrap_or("").to_string();
                let v: Value = serde_json::from_str(&s).unwrap_or(json!({}));
                let t = v.get("type").and_then(|x| x.as_str()).unwrap_or("");
                if t == "response.function_call_arguments.done" {
                    println!("[TOOL CALL] {}", s);
                    if call_id_opt.is_none() {
                        call_id_opt = v.get("call_id").and_then(|c| c.as_str()).map(|s| s.to_string());
                    }
                } else if t == "response.done" || t == "error" {
                    println!("[END/ERR] {}", s);
                    break;
                } else if t != "response.text.delta" {
                    println!("[EV] {}", t);
                }
            }
            Ok(Some(Err(e))) => {
                println!("WS error: {e}");
                break;
            }
            _ => {
                println!("... (waiting)");
            }
        }
    }

    // 5. If got tool call, test sending function_call_output + fresh frame + commit + response.create
    if let Some(call_id) = call_id_opt {
        println!("\n=== Testing tool result + fresh frame commit + response.create ===");
        let raw2 = liteskydive_lib::platform::capture::capture_raw_frame("primary").expect("capture");
        let (bytes2, _, _) = liteskydive_lib::platform::capture::encode_rgb_to_jpeg_bytes(&raw2.rgb, 1280, 70).unwrap();
        println!("Post-action JPEG size: {} bytes", bytes2.len());
        let img2_b64 = BASE64.encode(&bytes2);

        let receipt = json!({"ok": true, "code": "ok", "detail": "模拟工具已执行（探针测试未真实点击）"}).to_string();
        sink.send(Message::Text(json!({
            "type": "conversation.item.create",
            "item": { "type": "function_call_output", "call_id": call_id, "output": receipt }
        }).to_string().into())).await.unwrap();

        let silence = BASE64.encode(vec![0u8; 3200]);
        sink.send(Message::Text(json!({"type":"input_audio_buffer.append","audio":silence}).to_string().into())).await.unwrap();
        sink.send(Message::Text(json!({"type":"input_image_buffer.append","image":img2_b64}).to_string().into())).await.unwrap();
        sink.send(Message::Text(json!({"type":"input_audio_buffer.commit"}).to_string().into())).await.unwrap();
        sink.send(Message::Text(json!({
            "type": "response.create",
            "response": { "modalities": ["text"] }
        }).to_string().into())).await.unwrap();

        let deadline = tokio::time::Instant::now() + Duration::from_secs(25);
        while tokio::time::Instant::now() < deadline {
            match tokio::time::timeout(Duration::from_millis(5000), stream.next()).await {
                Ok(Some(Ok(msg))) => {
                    let s = msg.to_text().unwrap_or("").to_string();
                    let v: Value = serde_json::from_str(&s).unwrap_or(json!({}));
                    let t = v.get("type").and_then(|x| x.as_str()).unwrap_or("");
                    if t == "response.function_call_arguments.done" || t == "response.done" || t == "error" {
                        println!("[NEXT] {}", s);
                        if t == "response.done" || t == "error" { break; }
                    } else if t != "response.text.delta" {
                        println!("[EV2] {}", t);
                    }
                }
                _ => println!("... (waiting next)"),
            }
        }
    }

    let _ = sink.close().await;
}

fn summarize_msg(msg: &Message) -> String {
    match msg {
        Message::Text(t) => {
            let s = t.as_str();
            if s.len() > 900 { format!("{}...(truncated)", &s[..900]) } else { s.to_string() }
        }
        other => format!("{:?}", other),
    }
}
