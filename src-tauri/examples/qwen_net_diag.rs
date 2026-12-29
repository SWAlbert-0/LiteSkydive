use futures_util::{SinkExt, StreamExt};
use serde_json::{json, Value};
use std::time::{Duration, Instant};
use tokio_tungstenite::tungstenite::client::IntoClientRequest;
use tokio_tungstenite::tungstenite::http::HeaderValue;
use tokio_tungstenite::tungstenite::Message;

#[tokio::main]
async fn main() {
    let cfg = liteskydive_lib::config::load_config();
    let provider = cfg.providers.iter().find(|p| p.id == "bailian").unwrap();
    let model = "qwen3.8-omni-flash-realtime";

    // Fetch real IP via DoH to 223.5.5.5 (IP literal, bypasses fake-IP domain DNS)
    let real_ip = fetch_real_ip().await;
    println!("Resolved via local system/Clash: {:?}", resolve_system("dashscope.aliyuncs.com"));
    println!("Real Aliyun IP via DoH 223.5.5.5: {:?}", real_ip);

    println!("\n=== GROUP A: Domain connection (via Clash TUN / fake-IP) ===");
    run_group("dashscope.aliyuncs.com", None, provider.api_key.as_str(), model).await;

    if let Some(ip) = real_ip {
        println!("\n=== GROUP B: Direct real IP (TLS SNI=dashscope.aliyuncs.com, bypassing fake-IP) ===");
        run_group("dashscope.aliyuncs.com", Some(ip), provider.api_key.as_str(), model).await;
    }
}

fn resolve_system(host: &str) -> Vec<String> {
    std::net::ToSocketAddrs::to_socket_addrs(&(host, 443))
        .map(|it| it.map(|s| s.ip().to_string()).collect())
        .unwrap_or_default()
}

async fn fetch_real_ip() -> Option<String> {
    let client = reqwest::Client::builder()
        .timeout(Duration::from_secs(8))
        .danger_accept_invalid_certs(true)
        .build()
        .ok()?;
    let resp = client
        .get("https://223.5.5.5/resolve?name=dashscope.aliyuncs.com&type=1")
        .send()
        .await
        .ok()?;
    let text = resp.text().await.ok()?;
    let v: Value = serde_json::from_str(&text).ok()?;
    v.get("Answer")?
        .as_array()?
        .iter()
        .filter_map(|a| a.get("data").and_then(|d| d.as_str()))
        .find(|ip| !ip.starts_with("198.18."))
        .map(|s| s.to_string())
}

async fn run_group(host_header_domain: &str, direct_ip: Option<String>, api_key: &str, model: &str) {
    let connect_start = Instant::now();
    let ws_url = format!("wss://{host_header_domain}/api-ws/v1/realtime?model={model}");
    let mut req = ws_url.as_str().into_client_request().unwrap();
    req.headers_mut().insert("Authorization", HeaderValue::from_str(&format!("Bearer {api_key}")).unwrap());

    let ws_result: Result<tokio_tungstenite::WebSocketStream<tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>>, String> = async {
        if let Some(ip) = &direct_ip {
            let tcp = tokio::net::TcpStream::connect((ip.as_str(), 443)).await.map_err(|e| e.to_string())?;
            let connector = tokio_native_tls::TlsConnector::from(
                native_tls::TlsConnector::builder().build().map_err(|e| e.to_string())?,
            );
            let tls = connector.connect(host_header_domain, tcp).await.map_err(|e| e.to_string())?;
            let (ws, _) = tokio_tungstenite::client_async(req, tokio_tungstenite::MaybeTlsStream::NativeTls(tls))
                .await
                .map_err(|e| e.to_string())?;
            Ok(ws)
        } else {
            let (ws, _) = tokio_tungstenite::connect_async(req).await.map_err(|e| e.to_string())?;
            Ok(ws)
        }
    }
    .await;

    let ws = match ws_result {
        Ok(w) => w,
        Err(e) => {
            println!("Connect failed: {e}");
            return;
        }
    };
    println!("Connected in {} ms", connect_start.elapsed().as_millis());
    let (mut sink, mut stream) = ws.split();

    // Build a synthetic desktop-like 1280x800 JPEG of 120KB
    let raw = liteskydive_lib::platform::capture::capture_raw_frame("primary").unwrap();
    let (jpg, _, _) = liteskydive_lib::platform::capture::encode_rgb_to_jpeg_bytes(&raw.rgb, 1280, 80).unwrap();
    let img_b64 = base64::Engine::encode(&base64::engine::general_purpose::STANDARD, &jpg);

    // Drain session.created
    let _ = tokio::time::timeout(Duration::from_secs(3), stream.next()).await;

    let tools: Value = liteskydive_lib::model::qwen_realtime::qwen_tool_definitions();
    let update = json!({
        "type": "session.update",
        "session": {
            "modalities": ["text"],
            "instructions": "你是桌面操控助手。每次根据屏幕图片调用一个工具函数推进任务，不要输出多余解释。",
            "turn_detection": Value::Null,
            "tools": tools,
            "max_tokens": 1024
        }
    });
    sink.send(Message::Text(update.to_string().into())).await.unwrap();

    // Wait for session.updated
    loop {
        if let Ok(Some(Ok(Message::Text(t)))) = tokio::time::timeout(Duration::from_secs(5), stream.next()).await {
            if t.contains("\"session.updated\"") { break; }
        } else { break; }
    }

    let silence = base64::Engine::encode(&base64::engine::general_purpose::STANDARD, vec![0u8; 12_800]);

    // Turn 1: initial text
    sink.send(Message::Text(json!({"type":"input_audio_buffer.append","audio":silence}).to_string().into())).await.unwrap();
    sink.send(Message::Text(json!({"type":"input_image_buffer.append","image":img_b64}).to_string().into())).await.unwrap();
    sink.send(Message::Text(json!({"type":"input_audio_buffer.commit"}).to_string().into())).await.unwrap();
    sink.send(Message::Text(json!({
        "type": "response.create",
        "response": { "modalities": ["text"], "instructions": "打开记事本输入 Hello。请调用第一个工具。" }
    }).to_string().into())).await.unwrap();

    for turn in 1..=6u32 {
        let turn_start = Instant::now();
        let mut created_ms: Option<u128> = None;
        let mut call_info: Option<(String, String, String)> = None;
        let mut done_ms: Option<u128> = None;
        let mut err_msgs: Vec<String> = Vec::new();

        while turn_start.elapsed() < Duration::from_secs(20) {
            let rem = Duration::from_secs(20) - turn_start.elapsed();
            match tokio::time::timeout(rem, stream.next()).await {
                Ok(Some(Ok(Message::Text(t)))) => {
                    if let Ok(v) = serde_json::from_str::<Value>(&t) {
                        let ty = v.get("type").and_then(|x| x.as_str()).unwrap_or("");
                        if ty == "response.created" {
                            created_ms = Some(turn_start.elapsed().as_millis());
                        } else if ty == "response.function_call_arguments.done" {
                            call_info = Some((
                                v.get("call_id").and_then(|x| x.as_str()).unwrap_or("").to_string(),
                                v.get("name").and_then(|x| x.as_str()).unwrap_or("").to_string(),
                                v.get("arguments").and_then(|x| x.as_str()).unwrap_or("").to_string(),
                            ));
                        } else if ty == "response.done" {
                            done_ms = Some(turn_start.elapsed().as_millis());
                            break;
                        } else if ty == "error" {
                            err_msgs.push(t.to_string());
                        }
                    }
                }
                other => {
                    err_msgs.push(format!("Stream ended / timeout: {:?}", other.is_ok()));
                    break;
                }
            }
        }

        println!(
            "Turn {}: response.created={:?}ms, response.done={:?}ms, call={} {:?}, errors={:?}",
            turn,
            created_ms,
            done_ms,
            call_info.as_ref().map(|c| c.1.as_str()).unwrap_or("none"),
            call_info.as_ref().map(|c| c.2.clone()),
            err_msgs
        );

        if let Some((cid, name, _args)) = call_info {
            if name == "finish" {
                println!("Model called finish on turn {}", turn);
                break;
            }
            // Mock tool receipt + fresh frame commit for next turn (simulated)
            sink.send(Message::Text(json!({
                "type": "conversation.item.create",
                "item": { "type": "function_call_output", "call_id": cid, "output": format!("模拟执行 {} 成功（第 {} 步）", name, turn) }
            }).to_string().into())).await.unwrap();
            sink.send(Message::Text(json!({"type":"input_audio_buffer.append","audio":silence}).to_string().into())).await.unwrap();
            sink.send(Message::Text(json!({"type":"input_image_buffer.append","image":img_b64}).to_string().into())).await.unwrap();
            sink.send(Message::Text(json!({"type":"input_audio_buffer.commit"}).to_string().into())).await.unwrap();
            sink.send(Message::Text(json!({
                "type": "response.create",
                "response": { "modalities": ["text"] }
            }).to_string().into())).await.unwrap();
        } else {
            println!("No tool call on turn {}, stopping group.", turn);
            break;
        }
    }

    let _ = sink.close().await;
}
